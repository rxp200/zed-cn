mod persistence;
pub mod port_forwarding;
pub mod terminal_element;
mod terminal_notification;
pub mod terminal_panel;
mod terminal_path_like_target;
pub mod terminal_scrollbar;

use anyhow::Context as _;
use editor::{
    Editor, EditorSettings, actions::SelectAll, blink_manager::BlinkManager,
    ui_scrollbar_settings_from_raw,
};
use gpui::{
    Action, AnyElement, App, ClipboardEntry, Corners, DismissEvent, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, Font, KeyContext, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, Pixels, Point as GpuiPoint, Rems, Render, ScrollEvent, Styled, Subscription,
    Task, TaskExt, WeakEntity, WindowBounds, actions, anchored, deferred, div, point,
};
use menu;
use persistence::TerminalDb;
use project::{Project, ProjectEntryId, search::SearchQuery};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{
    SeedQuerySetting, Settings, SettingsStore, TerminalBell, TerminalBlink, WorkingDirectory,
};
use std::{
    any::Any,
    cmp,
    ops::Range as StdRange,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use task::TaskId;
use terminal::{
    Clear, Copy, Event, HoveredWord, MaybeNavigationTarget, Modes, MouseInputMode, Paste,
    PasteText, Point, Range, ScrollLineDown, ScrollLineUp, ScrollPageDown, ScrollPageUp,
    ScrollToBottom, ScrollToTop, Search, ShowCharacterPalette, TaskState, TaskStatus, Terminal,
    TerminalBounds, ToggleViMode,
    terminal_settings::{CursorShape, TerminalSettings},
};
use terminal_element::TerminalElement;
use terminal_notification::{
    LongTaskFinished, LongTaskNotification, LongTaskTracker, TerminalNotificationStack,
};
use terminal_panel::TerminalPanel;
use terminal_path_like_target::{hover_path_like_target, open_path_like_target};
use terminal_scrollbar::TerminalScrollHandle;
use ui::{
    ContextMenu, Divider, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
    scrollbars::{self, ScrollbarVisibility},
};
use util::ResultExt;
use workspace::{
    CloseActiveItem, DraggedSelection, DraggedTab, MultiWorkspace, NewCenterTerminal, NewTerminal,
    Pane, Toast, ToolbarItemLocation, Workspace, WorkspaceId, delete_unloaded_items,
    item::{
        HighlightedText, Item, ItemEvent, SerializableItem, TabContentParams, TabTooltipContent,
    },
    notifications::{NotificationId, NotifyTaskExt as _},
    register_serializable_item,
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};
use zed_actions::{agent::AddSelectionToThread, assistant::InlineAssist};

struct ImeState {
    marked_text: String,
}

fn viewport_line_for_point(point: Point, display_offset: usize) -> Option<usize> {
    let display_offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
    let line = point.line.saturating_add(display_offset);
    if line < 0 {
        None
    } else {
        usize::try_from(line).ok()
    }
}

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const TEMPORARY_CLIPBOARD_FILE_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TEMPORARY_CLIPBOARD_FILE_BYTES: usize = 100 * 1024 * 1024;

fn create_local_temporary_clipboard_file(
    suggested_name: &str,
    bytes: &[u8],
) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        bytes.len() <= MAX_TEMPORARY_CLIPBOARD_FILE_BYTES,
        i18n::t!("4cf47d6d42e6d1e5")
    );
    let original_name = suggested_name;
    let suggested_name = Path::new(original_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && name.len() <= 255)
        .context(i18n::t!("11a4c394cfe4051c"))?;
    anyhow::ensure!(
        suggested_name == original_name,
        i18n::t!("11a4c394cfe4051c")
    );
    let directory = std::env::temp_dir().join("zed-clipboard-files");
    std::fs::create_dir_all(&directory)?;
    cleanup_local_temporary_clipboard_files(&directory);

    let extension = Path::new(suggested_name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    let stem = Path::new(suggested_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("clipboard-file");
    let path = directory.join(format!("{stem}-{}{extension}", uuid::Uuid::new_v4()));
    let staging_path = directory.join(format!(".{}.part", uuid::Uuid::new_v4()));
    std::fs::write(&staging_path, bytes)?;
    if let Err(error) = std::fs::rename(&staging_path, &path) {
        if let Err(cleanup_error) = std::fs::remove_file(&staging_path) {
            log::warn!("failed to remove clipboard staging file: {cleanup_error:#}");
        }
        return Err(error.into());
    }
    Ok(path)
}

fn cleanup_local_temporary_clipboard_files(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let expired = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= TEMPORARY_CLIPBOARD_FILE_RETENTION);
        if expired && let Err(error) = std::fs::remove_file(entry.path()) {
            log::warn!("failed to remove expired clipboard file: {error:#}");
        }
    }
}

/// Event to transmit the scroll from the element to the view
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollTerminal(pub i32);

/// Sends the specified text directly to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendText(String);

/// Sends a keystroke sequence to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendKeystroke(String);

actions!(
    terminal,
    [
        /// Reruns the last executed task in the terminal.
        RerunTask,
    ]
);

/// Renames the terminal tab.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct RenameTerminal;

/// Moves the terminal tab to a new window.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct MoveTerminalToNewWindow;

/// Takes input control of a hosted terminal that another client is driving.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
#[serde(deny_unknown_fields)]
pub struct TakeHostedTerminalControl;

/// Leaves a hosted terminal running while closing this view.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
#[serde(deny_unknown_fields)]
pub struct DetachHostedTerminal;

/// Ends a hosted terminal for every attached client.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
#[serde(deny_unknown_fields)]
pub struct TerminateHostedTerminal;

/// Promotes the focused remote terminal so it keeps running without this client.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
#[serde(deny_unknown_fields)]
pub struct HostTerminal;

/// Which hosted-terminal actions a terminal offers. Promotion and the hosted
/// actions are mutually exclusive: once a session is hosted the menu must offer
/// termination and detach instead of hosting it a second time.
#[derive(Debug, PartialEq, Eq)]
struct HostedTerminalActions {
    can_host: bool,
    can_manage: bool,
}

fn hosted_terminal_actions(
    hostable: bool,
    hosted: bool,
    _controls_input: bool,
) -> HostedTerminalActions {
    HostedTerminalActions {
        can_host: hostable && !hosted,
        can_manage: hosted,
    }
}

/// Creates a read-only snapshot with the terminal's retained scrollback.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct FreezeTerminalToNewWindow;

pub fn init(cx: &mut App) {
    terminal_panel::init(cx);
    TerminalNotificationStack::init(cx);

    register_serializable_item::<TerminalView>(cx);

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(TerminalView::deploy);
    })
    .detach();
}

pub struct BlockProperties {
    pub height: u8,
    pub render: Box<dyn Send + Fn(&mut BlockContext) -> AnyElement>,
}

pub struct BlockContext<'a, 'b> {
    pub window: &'a mut Window,
    pub context: &'b mut App,
    pub dimensions: TerminalBounds,
}

///A terminal view, maintains the PTY's file handles and communicates with the terminal
pub struct TerminalView {
    terminal: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    //Currently using iTerm bell, show bell emoji in tab until input is received
    has_bell: bool,
    context_menu: Option<(Entity<ContextMenu>, GpuiPoint<Pixels>, Subscription)>,
    /// This view promoted its remote session, so closing it only detaches.
    hosted: bool,
    /// Server-side session id of the hosted terminal, required by management
    /// operations. `None` for ordinary terminals.
    hosted_session_id: Option<String>,
    cursor_shape: CursorShape,
    blink_manager: Entity<BlinkManager>,
    mode: TerminalMode,
    /// Corner radii for the terminal's background, for when it's embedded in a
    /// container with rounded corners.
    ///
    /// GPUI can't clip children to rounded corners, so without this the square
    /// background paints over the container's corners. Only the background is
    /// rounded, terminal content isn't clipped.
    background_corner_radii: Option<Corners<Rems>>,
    content_top_padding: Rems,
    read_only: bool,
    // Explicit override for whether workspace-specific context menu actions are shown.
    // When `None`, visibility is derived from `mode` (hidden for embedded terminals).
    show_workspace_actions: Option<bool>,
    blinking_terminal_enabled: bool,
    needs_serialize: bool,
    custom_title: Option<String>,
    hover: Option<HoverTarget>,
    hover_tooltip_update: Task<()>,
    workspace_id: Option<WorkspaceId>,
    show_breadcrumbs: bool,
    block_below_cursor: Option<Rc<BlockProperties>>,
    scroll_top: Pixels,
    scroll_handle: TerminalScrollHandle,
    ime_state: Option<ImeState>,
    self_handle: WeakEntity<Self>,
    rename_editor: Option<Entity<Editor>>,
    rename_editor_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _terminal_subscriptions: Vec<Subscription>,
    terminal_activity: TerminalActivity,
    /// Tracks the current busy period or task run for long-task notifications.
    long_task_tracker: LongTaskTracker,
    _activity_monitor: Task<()>,
    /// Coalesces remote port detection: output arrives in many small frames, and
    /// scanning the last lines plus the project roots for every frame costs far
    /// more than the scan itself reveals.
    port_detection_task: Option<Task<()>>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum TerminalActivity {
    /// The program running in the terminal produced output recently.
    Active,
    /// No program output for [`TERMINAL_ACTIVITY_IDLE_DELAY`].
    #[default]
    Idle,
}

/// How long a terminal may stay without program output before the tab indicator
/// reports the idle (yellow) state.
const TERMINAL_ACTIVITY_IDLE_DELAY: Duration = Duration::from_secs(3);

/// Trailing debounce for scanning remote terminal output for forwarded ports.
const PORT_DETECTION_DEBOUNCE: Duration = Duration::from_millis(250);

/// Formats how long a finished task ran, reusing the wording the system monitor
/// uses for how long a machine has been running.
fn format_task_duration(duration: Duration) -> SharedString {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    if hours > 0 {
        SharedString::from(i18n::t!(
            "2bfeae000bf3a9b4",
            hours = hours,
            minutes = minutes
        ))
    } else {
        SharedString::from(i18n::t!("44a2145e240e5994", minutes = minutes))
    }
}

#[derive(Default, Clone)]
pub enum TerminalMode {
    #[default]
    Standalone,
    Embedded {
        max_lines_when_unfocused: Option<usize>,
    },
}

#[derive(Clone)]
pub enum ContentMode {
    Scrollable,
    Inline {
        displayed_lines: usize,
        total_lines: usize,
    },
}

impl ContentMode {
    pub fn is_limited(&self) -> bool {
        match self {
            ContentMode::Scrollable => false,
            ContentMode::Inline {
                displayed_lines,
                total_lines,
            } => displayed_lines < total_lines,
        }
    }

    pub fn is_scrollable(&self) -> bool {
        matches!(self, ContentMode::Scrollable)
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, Eq, PartialEq))]
struct HoverTarget {
    tooltip: String,
    hovered_word: HoveredWord,
}

impl EventEmitter<Event> for TerminalView {}
impl EventEmitter<ItemEvent> for TerminalView {}
impl EventEmitter<SearchEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    ///Create a new Terminal in the current working directory or the user's home directory
    pub fn deploy(
        workspace: &mut Workspace,
        action: &NewCenterTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let local = action.local;
        let working_directory = default_working_directory(workspace, cx);
        TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
            if local {
                project.create_local_terminal(cx)
            } else {
                project.create_terminal_shell(working_directory, cx)
            }
        })
        .detach_and_log_err(cx);
    }

    fn move_to_new_window(
        &mut self,
        _: &MoveTerminalToNewWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let source_item = cx.entity();
        let source_pane = workspace.read(cx).pane_for(&source_item).or_else(|| {
            workspace
                .read(cx)
                .panel::<TerminalPanel>(cx)?
                .read(cx)
                .center
                .panes()
                .into_iter()
                .find(|pane| pane.read(cx).index_for_item(&source_item).is_some())
                .cloned()
        });
        let Some(source_pane) = source_pane else {
            return;
        };
        Self::schedule_detach_to_new_window(source_item, source_pane, window, cx);
    }

    pub(crate) fn adopt_hosted_session(
        &mut self,
        session_id: String,
        controls_input: bool,
        cx: &mut Context<Self>,
    ) {
        self.hosted = true;
        self.hosted_session_id = Some(session_id);
        self.terminal.update(cx, |terminal, _| {
            terminal.set_remote_controls_input(controls_input);
        });
        cx.notify();
    }

    fn hosted_terminal_actions(&self, cx: &mut Context<Self>) -> HostedTerminalActions {
        let terminal = self.terminal.read(cx);
        let hostable = !terminal.remote_session_ended()
            && terminal.remote_terminal_identity().is_some()
            && self
                .project
                .upgrade()
                .is_some_and(|project| project.read(cx).supports_hosted_terminals(cx));
        let controls_input = terminal.remote_controls_input();
        hosted_terminal_actions(
            hostable,
            self.hosted || self.hosted_session_id.is_some(),
            controls_input,
        )
    }

    /// Promotion never restarts the shell: the remote server marks the existing
    /// session as hosted and only the closing behavior changes.
    fn host_terminal(&mut self, _: &HostTerminal, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        if self.hosted
            || self.hosted_session_id.is_some()
            || self.terminal.read(cx).remote_session_ended()
        {
            return;
        }
        let Some((server_instance_id, terminal_id)) =
            self.terminal.read(cx).remote_terminal_identity()
        else {
            return;
        };
        let name = self.display_title(false, cx);
        let request = project.update(cx, |project, cx| {
            project.remote_client().map(|client| {
                client
                    .read(cx)
                    .host_terminal(server_instance_id, terminal_id, name)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(request) = request else {
                return;
            };
            match request.await {
                Ok(response) => {
                    this.update_in(cx, |this, _window, cx| {
                        this.hosted = true;
                        this.hosted_session_id = Some(response.session_id);
                        this.terminal.update(cx, |terminal, _| {
                            terminal.set_remote_controls_input(true);
                        });
                        cx.notify();
                    })
                    .ok();
                }
                Err(error) => {
                    log::error!("failed to host terminal: {error:#}");
                }
            }
        })
        .detach();
    }

    fn take_hosted_terminal_control(
        &mut self,
        _: &TakeHostedTerminalControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.hosted_session_id.clone() else {
            return;
        };
        let Some((_, terminal_id)) = self.terminal.read(cx).remote_terminal_identity() else {
            return;
        };
        let request = self.project.upgrade().and_then(|project| {
            project.read_with(cx, |project, cx| {
                project.remote_client().map(|client| {
                    client
                        .read(cx)
                        .take_hosted_terminal_control(session_id, terminal_id)
                })
            })
        });
        let Some(request) = request else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| match request.await {
            Ok(response) => {
                this.update_in(cx, |this, _window, cx| {
                    this.terminal.update(cx, |terminal, _| {
                        terminal.set_remote_controls_input(response.controls_input);
                    });
                    cx.notify();
                })
                .ok();
            }
            Err(error) => {
                log::error!("failed to take hosted terminal control: {error:#}");
            }
        })
        .detach();
    }

    /// Closing a hosted terminal only detaches this view; the remote program
    /// keeps running. Termination is a separate, explicit action.
    fn detach_hosted_terminal(
        &mut self,
        _: &DetachHostedTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.hosted_session_id.clone() else {
            return;
        };
        let request = self.project.upgrade().and_then(|project| {
            project.read_with(cx, |project, cx| {
                project
                    .remote_client()
                    .map(|client| client.read(cx).detach_hosted_terminal(session_id))
            })
        });
        if let Some(request) = request {
            cx.spawn_in(window, async move |this, cx| {
                if let Err(error) = request.await {
                    log::error!("failed to detach hosted terminal: {error:#}");
                    return;
                }
                // Leaves only this view: the session keeps running on the remote
                // host, so the tab that belonged to it must close, not whichever
                // tab happens to be active.
                this.update_in(cx, |this, _window, cx| {
                    this.terminal.update(cx, |terminal, _| {
                        terminal.end_remote_session();
                    });
                    this.hosted = false;
                    this.hosted_session_id = None;
                    cx.emit(ItemEvent::CloseItem);
                })
                .ok();
            })
            .detach();
        }
    }

    fn terminate_hosted_terminal(
        &mut self,
        _: &TerminateHostedTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, terminal_id)) = self.terminal.read(cx).remote_terminal_identity() else {
            return;
        };
        let request = self.project.upgrade().and_then(|project| {
            project.read_with(cx, |project, cx| {
                project
                    .remote_client()
                    .map(|client| client.read(cx).unhost_terminal(terminal_id))
            })
        });
        let Some(request) = request else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            match request.await {
                Ok(()) => {
                    // Only retention changes; the same PTY and foreground program survive.
                    this.update_in(cx, |this, _window, cx| {
                        this.hosted_session_id = None;
                        this.hosted = false;
                        this.terminal.update(cx, |terminal, _| {
                            terminal.set_remote_controls_input(true);
                        });
                        cx.notify();
                    })
                    .ok();
                }
                Err(error) => {
                    log::error!("failed to cancel terminal hosting: {error:#}");
                    this.update_in(cx, |this, _, cx| {
                        if let Some(workspace) = this.workspace.upgrade() {
                            workspace.update(cx, |workspace, cx| workspace.show_error(error, cx));
                        }
                    })
                    .log_err();
                }
            }
        })
        .detach();
    }

    fn freeze_to_new_window(
        &mut self,
        _: &FreezeTerminalToNewWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let terminal = cx.new(|cx| {
            self.terminal
                .read(cx)
                .frozen_snapshot_builder(cx)
                .subscribe(cx)
        });
        let title = i18n::t_args!("e5b6b8bc67e69536", self.tab_content_text(0, cx));
        let frozen_view = cx.new(|cx| {
            let mut view = TerminalView::new(
                terminal,
                workspace.downgrade(),
                None,
                self.project.clone(),
                window,
                cx,
            )
            .with_read_only(true);
            view.custom_title = Some(title);
            view
        });
        Workspace::open_item_clone_window(workspace, Box::new(frozen_view), window, cx);
    }

    fn schedule_detach_to_new_window(
        source_item: Entity<Self>,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let source_window = window.window_handle();
        cx.defer(move |cx| {
            source_window
                .update(cx, |_, window, cx| {
                    Self::detach_to_new_window(source_item, source_pane, window, cx);
                })
                .ok();
        });
    }

    fn schedule_detach_to_window(
        source_item: Entity<Self>,
        target_window: gpui::AnyWindowHandle,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let source_window = window.window_handle();
        cx.defer(move |cx| {
            source_window
                .update(cx, |_, window, cx| {
                    Self::detach_to_window(source_item, target_window, source_pane, window, cx);
                })
                .ok();
        });
    }

    fn detach_to_window(
        source_item: Entity<Self>,
        target_window: gpui::AnyWindowHandle,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let item_id = source_item.entity_id();
        source_pane.update(cx, |pane, cx| {
            pane.remove_item(item_id, false, false, window, cx);
        });
        let move_result = target_window.update(cx, |root, destination, cx| {
            let Ok(multi_workspace) = root.downcast::<MultiWorkspace>() else {
                return false;
            };
            let destination_workspace = multi_workspace.read(cx).workspace().clone();
            let destination_pane = destination_workspace.read(cx).active_pane().clone();
            destination_pane.update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(source_item.clone()),
                    true,
                    true,
                    None,
                    destination,
                    cx,
                );
            });
            source_item.update(cx, |terminal_view, cx| {
                terminal_view.rebind_workspace(destination_workspace.downgrade(), destination, cx);
            });
            destination.activate_window();
            true
        });

        if !matches!(move_result, Ok(true)) {
            source_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(source_item), true, true, None, window, cx);
            });
            return false;
        }

        true
    }

    fn detach_to_new_window(
        source_item: Entity<Self>,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(source_workspace) = source_item.read(cx).workspace.upgrade() else {
            return false;
        };
        let item_id = source_item.entity_id();
        let project = source_workspace.read(cx).project().clone();
        let app_state = source_workspace.read(cx).app_state().clone();
        let size = window.viewport_size();
        let position = window.window_bounds().get_bounds().origin + point(px(32.), px(32.));
        let mut options = (app_state.build_window_options)(None, cx);
        options.window_bounds = Some(WindowBounds::Windowed(gpui::Bounds::new(position, size)));

        let result = cx.open_window(options, move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new_auxiliary(project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        });
        let Ok(destination_window) = result else {
            return false;
        };

        source_pane.update(cx, |pane, cx| {
            pane.remove_item(item_id, false, false, window, cx);
        });
        let move_result = destination_window.update(cx, |multi_workspace, destination, cx| {
            let destination_workspace = multi_workspace.workspace().clone();
            let destination_pane = destination_workspace.read(cx).active_pane().clone();
            destination_pane.update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(source_item.clone()),
                    true,
                    true,
                    None,
                    destination,
                    cx,
                );
            });
            source_item.update(cx, |terminal_view, cx| {
                terminal_view.rebind_workspace(destination_workspace.downgrade(), destination, cx);
            });
            destination.activate_window();
        });

        if move_result.is_err() {
            destination_window
                .update(cx, |_, destination, _| destination.remove_window())
                .ok();
            source_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(source_item), true, true, None, window, cx);
            });
            return false;
        }

        true
    }

    fn rebind_workspace(
        &mut self,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace.clone();
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&self.terminal, workspace, window, cx);
        cx.notify();
    }

    pub fn new(
        terminal: Entity<Terminal>,
        workspace: WeakEntity<Workspace>,
        workspace_id: Option<WorkspaceId>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_handle = workspace.clone();
        let terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, workspace, window, cx);

        let focus_handle = cx.focus_handle();
        let focus_in = cx.on_focus_in(&focus_handle, window, |terminal_view, window, cx| {
            terminal_view.focus_in(window, cx);
        });
        let focus_out = cx.on_focus_out(
            &focus_handle,
            window,
            |terminal_view, _event, window, cx| {
                terminal_view.focus_out(window, cx);
            },
        );
        let cursor_shape = TerminalSettings::get_global(cx).cursor_shape;

        let scroll_handle = TerminalScrollHandle::new(terminal.read(cx));

        let blink_manager = cx.new(|cx| {
            BlinkManager::new(
                CURSOR_BLINK_INTERVAL,
                |cx| {
                    !matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::Off
                    )
                },
                cx,
            )
        });

        let subscriptions = vec![
            focus_in,
            focus_out,
            cx.observe(&blink_manager, |_, _, cx| cx.notify()),
            cx.observe_global::<SettingsStore>(Self::settings_changed),
        ];

        let activity_monitor = cx.spawn(async move |terminal_view: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(TERMINAL_ACTIVITY_IDLE_DELAY)
                    .await;
                let still_alive = terminal_view
                    .update_in(cx, |terminal_view, window, cx| {
                        terminal_view.refresh_terminal_activity(window, cx);
                    })
                    .is_ok();
                if !still_alive {
                    break;
                }
            }
        });

        let long_task_tracker = if terminal.read(cx).task().is_some() {
            LongTaskTracker::for_task(cx.background_executor().now())
        } else {
            LongTaskTracker::default()
        };

        Self {
            terminal,
            workspace: workspace_handle,
            project,
            has_bell: false,
            focus_handle,
            context_menu: None,
            hosted: false,
            hosted_session_id: None,
            cursor_shape,
            blink_manager,
            blinking_terminal_enabled: false,
            hover: None,
            hover_tooltip_update: Task::ready(()),
            mode: TerminalMode::Standalone,
            background_corner_radii: None,
            content_top_padding: Rems::ZERO,
            read_only: false,
            show_workspace_actions: None,
            workspace_id,
            show_breadcrumbs: TerminalSettings::get_global(cx).toolbar.breadcrumbs,
            block_below_cursor: None,
            scroll_top: Pixels::ZERO,
            scroll_handle,
            needs_serialize: false,
            custom_title: None,
            ime_state: None,
            self_handle: cx.entity().downgrade(),
            rename_editor: None,
            rename_editor_subscription: None,
            _subscriptions: subscriptions,
            _terminal_subscriptions: terminal_subscriptions,
            terminal_activity: TerminalActivity::Idle,
            long_task_tracker,
            _activity_monitor: activity_monitor,
            port_detection_task: None,
        }
    }

    /// Enable 'embedded' mode where the terminal displays the full content with an optional limit of lines.
    pub fn set_embedded_mode(
        &mut self,
        max_lines_when_unfocused: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.mode = TerminalMode::Embedded {
            max_lines_when_unfocused,
        };
        cx.notify();
    }

    /// Rounds the background without clipping terminal content to the corners.
    pub fn set_background_corner_radii(
        &mut self,
        corner_radii: Option<Corners<Rems>>,
        cx: &mut Context<Self>,
    ) {
        self.background_corner_radii = corner_radii;
        cx.notify();
    }

    pub fn set_content_top_padding(&mut self, padding: Rems, cx: &mut Context<Self>) {
        self.content_top_padding = padding;
        cx.notify();
    }

    fn content_background_corner_radii(
        &self,
        content_mode: &ContentMode,
        cx: &App,
    ) -> Corners<Rems> {
        let mut radii = self.background_corner_radii.unwrap_or_default();
        if content_mode.is_scrollable()
            && TerminalScrollbarSettingsWrapper.visibility(cx) != scrollbars::ShowScrollbar::Never
        {
            radii.top_right = Rems::ZERO;
            radii.bottom_right = Rems::ZERO;
        }
        radii
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Short human-readable label for the tab indicator and its tooltip.
    fn terminal_activity_description(&self) -> &'static str {
        match self.terminal_activity {
            TerminalActivity::Active => i18n::t!("17d54634d4f46244"),
            TerminalActivity::Idle => i18n::t!("ed45483647d6e663"),
        }
    }

    /// Recomputes the tab activity indicator from the terminal's last program
    /// output timestamp, repaints the tab when it changes, and notifies about a
    /// long-running task that has just finished while the terminal was unfocused.
    fn refresh_terminal_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let (last_output, task_status) = {
            let terminal = self.terminal.read(cx);
            (
                terminal.last_output_activity(),
                terminal.task().map(|task| task.status),
            )
        };

        let activity = if last_output
            .is_some_and(|at| now.duration_since(at) < TERMINAL_ACTIVITY_IDLE_DELAY)
        {
            TerminalActivity::Active
        } else {
            TerminalActivity::Idle
        };
        if activity != self.terminal_activity {
            self.terminal_activity = activity;
            cx.notify();
        }

        if self.read_only {
            return;
        }

        if let Some((outcome, started_at)) =
            self.long_task_tracker
                .observe(now, last_output, task_status)
        {
            self.notify_long_task_finished(outcome, started_at, window, cx);
        }
    }

    /// Shows the always-on-top popup that reports a long-running terminal task
    /// which finished while the user was looking at something else.
    fn notify_long_task_finished(
        &mut self,
        outcome: LongTaskFinished,
        started_at: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !TerminalSettings::get_global(cx).notify_on_long_task_finish {
            return;
        }
        if window.is_window_active() && self.focus_handle.is_focused(window) {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let duration = cx.background_executor().now().duration_since(started_at);
        let (title, icon, icon_color) = match outcome {
            LongTaskFinished::Task { success: true } => (
                i18n::t!("724e7ddd9b4223ba"),
                IconName::Check,
                Color::Success,
            ),
            LongTaskFinished::Task { success: false } => (
                i18n::t!("2a8f3aaf4986107c"),
                IconName::XCircle,
                Color::Error,
            ),
            LongTaskFinished::Idle => (
                i18n::t!("52a6a68fdf38acda"),
                IconName::Terminal,
                Color::Muted,
            ),
        };
        let project_name = self.project.upgrade().and_then(|project| {
            project
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .map(|worktree| SharedString::from(worktree.read(cx).root_name_str().to_string()))
        });

        let terminal_view = cx.entity();
        let source_window = window.window_handle();
        let stack = TerminalNotificationStack::global(cx);
        stack.update(cx, |stack, cx| {
            stack.push(
                LongTaskNotification {
                    title: SharedString::from(title),
                    caption: format_task_duration(duration),
                    project_name,
                    icon,
                    icon_color,
                },
                terminal_view,
                workspace.downgrade(),
                source_window,
                window,
                cx,
            );
        });
    }

    /// Fixes the view's input policy at construction, without restricting producer output
    /// or local navigation.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    fn mouse_input_mode(&self) -> MouseInputMode {
        if self.read_only {
            MouseInputMode::LocalSelection
        } else {
            MouseInputMode::ReportToTerminal
        }
    }

    /// Explicitly override whether workspace-specific context menu actions (e.g. creating or
    /// closing terminal tabs, inline assist) are shown.
    ///
    /// This lets hosts that aren't workspace panes (such as the agent panel) hide these
    /// actions without `terminal_view` needing to know about those hosts. When never called,
    /// visibility is derived from the terminal's `mode`.
    pub fn set_show_workspace_actions(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_workspace_actions = Some(show);
        cx.notify();
    }

    fn shows_workspace_actions(&self) -> bool {
        self.show_workspace_actions
            .unwrap_or_else(|| !matches!(self.mode, TerminalMode::Embedded { .. }))
    }

    const MAX_EMBEDDED_LINES: usize = 1_000;

    /// Returns the current `ContentMode` depending on the set `TerminalMode` and the current number of lines
    ///
    /// Note: Even in embedded mode, the terminal will fallback to scrollable when its content exceeds `MAX_EMBEDDED_LINES`
    pub fn content_mode(&self, window: &Window, cx: &App) -> ContentMode {
        match &self.mode {
            TerminalMode::Standalone => ContentMode::Scrollable,
            TerminalMode::Embedded {
                max_lines_when_unfocused,
            } => {
                let terminal = self.terminal.read(cx);
                let total_lines = terminal.total_lines();

                if total_lines > Self::MAX_EMBEDDED_LINES {
                    ContentMode::Scrollable
                } else {
                    let mut displayed_lines = terminal.used_lines().min(total_lines);

                    if !self.focus_handle.is_focused(window)
                        && let Some(max_lines) = max_lines_when_unfocused
                    {
                        displayed_lines = displayed_lines.min(*max_lines)
                    }

                    ContentMode::Inline {
                        displayed_lines,
                        total_lines,
                    }
                }
            }
        }
    }

    /// Sets the marked (pre-edit) text from the IME.
    pub(crate) fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if text.is_empty() {
            return self.clear_marked_text(cx);
        }
        self.ime_state = Some(ImeState { marked_text: text });
        cx.notify();
    }

    /// Gets the current marked range (UTF-16).
    pub(crate) fn marked_text_range(&self) -> Option<StdRange<usize>> {
        self.ime_state
            .as_ref()
            .map(|state| 0..state.marked_text.encode_utf16().count())
    }

    /// Clears the marked (pre-edit) text state.
    pub(crate) fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.ime_state.is_some() {
            self.ime_state = None;
            cx.notify();
        }
    }

    /// Commits (sends) the given text to the PTY. Called by InputHandler::replace_text_in_range.
    pub(crate) fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if !self.read_only && !text.is_empty() {
            self.terminal.update(cx, |term, _| {
                term.input(text.to_string().into_bytes());
            });
        }
    }

    pub(crate) fn terminal_bounds(&self, cx: &App) -> TerminalBounds {
        self.terminal.read(cx).last_content().terminal_bounds
    }

    pub fn entity(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub fn has_bell(&self) -> bool {
        self.has_bell
    }

    pub fn custom_title(&self) -> Option<&str> {
        self.custom_title.as_deref()
    }

    /// Text shown for this terminal's tab.
    ///
    /// A manual rename is fixed until it is cleared. Otherwise the tab follows the
    /// title the program running in the terminal reports, which is the same text as
    /// the terminal breadcrumb, and falls back to the task/shell/process label when
    /// the program reports no title.
    fn display_title(&self, truncate: bool, cx: &App) -> String {
        if let Some(custom_title) = self
            .custom_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
        {
            return custom_title.clone();
        }
        self.terminal.read(cx).display_title(truncate)
    }

    pub fn set_custom_title(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        let label = label.filter(|l| !l.trim().is_empty());
        if self.custom_title != label {
            self.custom_title = label;
            self.needs_serialize = true;
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    pub(crate) fn mark_needs_serialize(&mut self, cx: &mut Context<Self>) {
        self.needs_serialize = true;
        cx.emit(ItemEvent::UpdateTab);
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_editor.is_some()
    }

    pub fn rename_editor_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.rename_editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self.rename_editor_subscription = None;
        if save {
            let new_label = editor.read(cx).text(cx).trim().to_string();
            let label = if new_label.is_empty() {
                None
            } else {
                // Only set custom_title if the text differs from the terminal's dynamic title.
                // This prevents subtle layout changes when clicking away without making changes.
                let terminal_title = self.terminal.read(cx).display_title(true);
                if new_label == terminal_title {
                    None
                } else {
                    Some(new_label)
                }
            };
            let hosted_rename = (self.hosted_session_id.is_some() && label.is_some()).then(|| {
                let name = label.clone().unwrap_or_default();
                let project = self.project.upgrade()?;
                let request = project.read_with(cx, |project, cx| {
                    project.remote_client().map(|client| {
                        client.read(cx).rename_hosted_terminal(
                            self.hosted_session_id.clone().unwrap_or_default(),
                            name,
                        )
                    })
                });
                request
            });
            self.set_custom_title(label, cx);
            if let Some(Some(request)) = hosted_rename {
                cx.spawn_in(window, async move |_, _| {
                    if let Err(error) = request.await {
                        eprintln!("failed to rename hosted terminal: {error:#}");
                    }
                })
                .detach();
            }
        }
        cx.notify();
        self.focus_handle.focus(window, cx);
    }

    pub fn rename_terminal(
        &mut self,
        _: &RenameTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal.read(cx).task().is_some() {
            return;
        }

        let current_label = self
            .custom_title
            .clone()
            .unwrap_or_else(|| self.terminal.read(cx).display_title(true));

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        let rename_editor_subscription = cx.subscribe_in(&rename_editor, window, {
            let rename_editor = rename_editor.clone();
            move |_this, _, event, window, cx| {
                if let editor::EditorEvent::Blurred = event {
                    // Defer to let focus settle (avoids canceling during double-click).
                    let rename_editor = rename_editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let still_current = this
                            .rename_editor
                            .as_ref()
                            .is_some_and(|current| current == &rename_editor);
                        if still_current && !rename_editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(false, window, cx);
                        }
                    });
                }
            }
        });

        self.rename_editor = Some(rename_editor.clone());
        self.rename_editor_subscription = Some(rename_editor_subscription);

        rename_editor.update(cx, |editor, cx| {
            editor.set_text(current_label, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub fn clear_bell(&mut self, cx: &mut Context<TerminalView>) {
        self.has_bell = false;
        cx.emit(Event::Wakeup);
    }

    pub fn deploy_context_menu(
        &mut self,
        position: GpuiPoint<Pixels>,
        has_selection: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let assistant_enabled = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<TerminalPanel>(cx))
            .is_some_and(|terminal_panel| terminal_panel.read(cx).assistant_enabled());
        let hosted_actions = self.hosted_terminal_actions(cx);
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(self.focus_handle.clone())
                .when(self.shows_workspace_actions(), |menu| {
                    menu.action(
                        i18n::t!("14ee5380fc86ff57"),
                        Box::new(NewTerminal::default()),
                    )
                    .action(
                        "New Center Terminal",
                        Box::new(NewCenterTerminal::default()),
                    )
                    .separator()
                })
                .when(hosted_actions.can_host, |menu| {
                    menu.action(i18n::t!("69178944fb4ed4a8"), Box::new(HostTerminal))
                        .separator()
                })
                .when(hosted_actions.can_manage, |menu| {
                    menu.action(i18n::t!("bf8e704f7a487c42"), Box::new(DetachHostedTerminal))
                        .action(
                            i18n::t!("2407c7a65bb97428"),
                            Box::new(TerminateHostedTerminal),
                        )
                        .separator()
                })
                .action(i18n::t!("63d90d977348ab1f"), Box::new(Copy))
                .when(
                    !self.read_only && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.action(i18n::t!("33517926747180e6"), Box::new(Paste))
                            .action(i18n::t!("8fae9fbef2834a42"), Box::new(PasteText))
                    },
                )
                .action(i18n::t!("3a5040b68abf75f9"), Box::new(SelectAll))
                .when(
                    !self.read_only && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| menu.action(i18n::t!("bce2377283c2455a"), Box::new(Clear)),
                )
                .when(
                    assistant_enabled && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.separator()
                            .when(!self.read_only, |menu| {
                                menu.action(
                                    i18n::t!("3c0a5576ae323683"),
                                    Box::new(InlineAssist::default()),
                                )
                            })
                            .when(has_selection && self.shows_workspace_actions(), |menu| {
                                menu.action(
                                    i18n::t!("967125d0b2614641"),
                                    Box::new(AddSelectionToThread),
                                )
                            })
                    },
                )
                .when(self.shows_workspace_actions(), |menu| {
                    menu.separator().action(
                        "Close Terminal Tab",
                        Box::new(CloseActiveItem {
                            save_intent: None,
                            close_pinned: true,
                        }),
                    )
                })
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu.0.focus_handle(cx).contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );

        self.context_menu = Some((context_menu, position, subscription));
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let settings = TerminalSettings::get_global(cx);
        let breadcrumb_visibility_changed = self.show_breadcrumbs != settings.toolbar.breadcrumbs;
        self.show_breadcrumbs = settings.toolbar.breadcrumbs;

        let should_blink = match settings.blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };
        let new_cursor_shape = settings.cursor_shape;
        let old_cursor_shape = self.cursor_shape;
        if old_cursor_shape != new_cursor_shape {
            self.cursor_shape = new_cursor_shape;
            self.terminal.update(cx, |term, _| {
                term.set_cursor_shape(self.cursor_shape);
            });
        }

        self.blink_manager.update(
            cx,
            if should_blink {
                BlinkManager::enable
            } else {
                BlinkManager::disable
            },
        );

        if breadcrumb_visibility_changed {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        }
        cx.notify();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        if self
            .terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
        {
            self.terminal.update(cx, |term, cx| {
                term.try_keystroke(
                    &Keystroke::parse("ctrl-cmd-space").unwrap(),
                    TerminalSettings::get_global(cx).option_as_meta,
                )
            });
        } else {
            window.show_character_palette();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.select_all());
        cx.notify();
    }

    fn rerun_task(&mut self, _: &RerunTask, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let task = self
            .terminal
            .read(cx)
            .task()
            .map(|task| terminal_rerun_override(&task.spawned_task.id))
            .unwrap_or_default();
        window.dispatch_action(Box::new(task), cx);
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.scroll_top = px(0.);
        self.terminal.update(cx, |term, _| term.clear());
        cx.notify();
    }

    fn max_scroll_top(&self, cx: &App) -> Pixels {
        let terminal = self.terminal.read(cx);

        let Some(block) = self.block_below_cursor.as_ref() else {
            return Pixels::ZERO;
        };

        let line_height = terminal.last_content().terminal_bounds.line_height;
        let viewport_lines = terminal.viewport_lines();
        let cursor_line = viewport_line_for_point(
            terminal.last_content.cursor.point,
            terminal.last_content.display_offset,
        )
        .unwrap_or_default();
        let max_scroll_top_in_lines =
            (block.height as usize).saturating_sub(viewport_lines.saturating_sub(cursor_line + 1));

        max_scroll_top_in_lines as f32 * line_height
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let terminal_content = self.terminal.read(cx).last_content();

        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let line_height = terminal_content.terminal_bounds.line_height;
            let y_delta = event.delta.pixel_delta(line_height).y;
            if y_delta < Pixels::ZERO || self.scroll_top > Pixels::ZERO {
                self.scroll_top = cmp::max(
                    Pixels::ZERO,
                    cmp::min(self.scroll_top - y_delta, self.max_scroll_top(cx)),
                );
                cx.notify();
                return;
            }
        }
        self.terminal.update(cx, |term, cx| {
            term.scroll_wheel(
                event,
                TerminalSettings::get_global(cx).scroll_multiplier.max(0.01),
                self.mouse_input_mode(),
            )
        });
    }

    fn is_alt_screen(&self, cx: &App) -> bool {
        self.terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
    }

    fn scroll_line_up(&mut self, _: &ScrollLineUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some()
            && terminal_content.display_offset == 0
            && self.scroll_top > Pixels::ZERO
        {
            let line_height = terminal_content.terminal_bounds.line_height;
            self.scroll_top = cmp::max(self.scroll_top - line_height, Pixels::ZERO);
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_up());
        cx.notify();
    }

    fn scroll_line_down(&mut self, _: &ScrollLineDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let max_scroll_top = self.max_scroll_top(cx);
            if self.scroll_top < max_scroll_top {
                let line_height = terminal_content.terminal_bounds.line_height;
                self.scroll_top = cmp::min(self.scroll_top + line_height, max_scroll_top);
            }
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_down());
        cx.notify();
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        if self.scroll_top == Pixels::ZERO {
            self.terminal.update(cx, |term, _| term.scroll_page_up());
        } else {
            let line_height = self
                .terminal
                .read(cx)
                .last_content
                .terminal_bounds
                .line_height();
            let visible_block_lines = (self.scroll_top / line_height) as usize;
            let viewport_lines = self.terminal.read(cx).viewport_lines();
            let visible_content_lines = viewport_lines - visible_block_lines;

            if visible_block_lines >= viewport_lines {
                self.scroll_top = ((visible_block_lines - viewport_lines) as f32) * line_height;
            } else {
                self.scroll_top = px(0.);
                self.terminal
                    .update(cx, |term, _| term.scroll_up_by(visible_content_lines));
            }
        }
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_page_down());
        let terminal = self.terminal.read(cx);
        if terminal.last_content().display_offset < terminal.viewport_lines() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_top());
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_bottom());
        if self.block_below_cursor.is_some() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn toggle_vi_mode(&mut self, _: &ToggleViMode, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.toggle_vi_mode());
        cx.notify();
    }

    pub fn should_show_cursor(&self, focused: bool, cx: &mut Context<Self>) -> bool {
        // Hide cursor when in embedded mode and not focused (read-only output like Agent panel)
        if let TerminalMode::Embedded { .. } = &self.mode {
            if !focused {
                return false;
            }
        }

        // For Standalone mode: always show cursor when not focused or in special modes
        if !focused
            || self
                .terminal
                .read(cx)
                .last_content
                .mode
                .contains(Modes::ALT_SCREEN)
        {
            return true;
        }

        // When focused, check blinking settings and blink manager state
        match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => true,
            TerminalBlink::TerminalControlled => {
                !self.blinking_terminal_enabled || self.blink_manager.read(cx).visible()
            }
            TerminalBlink::On => self.blink_manager.read(cx).visible(),
        }
    }

    pub fn pause_cursor_blinking(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
    }

    pub fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub fn set_block_below_cursor(
        &mut self,
        block: BlockProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.block_below_cursor = Some(Rc::new(block));
        self.scroll_to_bottom(&ScrollToBottom, window, cx);
        cx.notify();
    }

    pub fn clear_block_below_cursor(&mut self, cx: &mut Context<Self>) {
        self.block_below_cursor = None;
        self.scroll_top = Pixels::ZERO;
        cx.notify();
    }

    ///Attempt to paste the clipboard into the terminal
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.copy(None));
        cx.notify();
    }

    /// Specific handler for the [`editor::actions::Copy`] action in order for
    /// the `Edit > Copy` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_copy(
        &mut self,
        _: &editor::actions::Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy(&Copy, window, cx);
    }

    ///Attempt to paste the clipboard into the terminal
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if let Some(paths) = clipboard.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) if !paths.paths().is_empty() => Some(paths),
            _ => None,
        }) {
            self.paste_clipboard_paths(paths.paths(), window, cx);
            return;
        }

        if let Some(image) = clipboard.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(image) if !image.bytes.is_empty() => Some(image),
            _ => None,
        }) {
            self.paste_clipboard_file(
                format!("clipboard-image.{}", image.format.extension()),
                image.bytes.clone(),
                window,
                cx,
            );
            return;
        }

        if let Some(text) = clipboard.text() {
            self.terminal
                .update(cx, |terminal, _cx| terminal.paste(&text));
        }
    }

    /// Specific handler for the [`editor::actions::Paste`] action in order for
    /// the `Edit > Paste` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_paste(
        &mut self,
        _: &editor::actions::Paste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste(&Paste, window, cx);
    }

    ///Attempt to paste the clipboard text into the terminal
    fn paste_text(&mut self, _: &PasteText, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if let Some(text) = clipboard.text() {
            self.terminal
                .update(cx, |terminal, _cx| terminal.paste(&text));
        }
    }

    fn paste_clipboard_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            self.add_paths_to_terminal(paths, window, cx);
            return;
        };
        if project.read(cx).is_local() {
            self.add_paths_to_terminal(paths, window, cx);
            return;
        }

        if !self.remote_supports_temporary_files(&project, cx) {
            self.show_temporary_file_unavailable(&project, cx);
            return;
        }

        let fs = project.read(cx).fs().clone();
        let files = paths.to_vec();
        let terminal_view = cx.weak_entity();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let mut remote_paths = Vec::with_capacity(files.len());
            for path in files {
                let metadata = fs.metadata(&path).await?;
                let metadata = metadata.context(i18n::t!("6177a344b20d6fe9"))?;
                anyhow::ensure!(
                    !metadata.is_dir && !metadata.is_symlink && !metadata.is_fifo,
                    i18n::t!("5666db679f1d1f93")
                );
                anyhow::ensure!(
                    metadata.len <= MAX_TEMPORARY_CLIPBOARD_FILE_BYTES as u64,
                    i18n::t!("c41c2823fd0ecc2d")
                );
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context(i18n::t!("11a4c394cfe4051c"))?
                    .to_string();
                let bytes = fs.load_bytes(&path).await?;
                let task = project.read_with(cx, |project, cx| {
                    project.create_temporary_file(name, bytes, cx)
                });
                remote_paths.push(task.await?);
            }
            terminal_view.update_in(cx, |terminal_view, window, cx| {
                terminal_view.add_paths_to_terminal(&remote_paths, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn paste_clipboard_file(
        &mut self,
        suggested_name: String,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            self.write_local_temporary_file(suggested_name, bytes, window, cx);
            return;
        };
        if project.read(cx).is_local() {
            self.write_local_temporary_file(suggested_name, bytes, window, cx);
            return;
        }

        if !self.remote_supports_temporary_files(&project, cx) {
            self.show_temporary_file_unavailable(&project, cx);
            return;
        }

        let task = project
            .read(cx)
            .create_temporary_file(suggested_name, bytes, cx);
        let terminal_view = cx.weak_entity();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let path = task.await?;
            terminal_view.update_in(cx, |terminal_view, window, cx| {
                terminal_view.add_paths_to_terminal(&[path], window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn write_local_temporary_file(
        &mut self,
        suggested_name: String,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_view = cx.weak_entity();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let path = cx
                .background_spawn(async move {
                    create_local_temporary_clipboard_file(&suggested_name, &bytes)
                })
                .await?;
            terminal_view.update_in(cx, |terminal_view, window, cx| {
                terminal_view.add_paths_to_terminal(&[path], window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn remote_supports_temporary_files(&self, project: &Entity<Project>, cx: &App) -> bool {
        project.read(cx).supports_temporary_files(cx)
    }

    fn show_temporary_file_unavailable(&self, _project: &Entity<Project>, cx: &mut Context<Self>) {
        struct RemoteClipboardFilesUnavailable;

        let message = i18n::t!("0563b4a650b98e46");
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(
                    Toast::new(
                        NotificationId::unique::<RemoteClipboardFilesUnavailable>(),
                        message,
                    ),
                    cx,
                );
            })
            .ok();
    }

    pub fn add_paths_to_terminal(&self, paths: &[PathBuf], window: &mut Window, cx: &mut App) {
        if self.read_only {
            return;
        }
        let mut text = paths
            .iter()
            .filter_map(|path| Some(format!(" {}", shlex::try_quote(path.to_str()?).ok()?)))
            .collect::<String>();
        text.push(' ');
        window.focus(&self.focus_handle(cx), cx);
        self.terminal.update(cx, |terminal, _| {
            terminal.paste(&text);
        });
    }

    fn send_text(&mut self, text: &SendText, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.clear_bell(cx);
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
        self.terminal.update(cx, |term, _| {
            term.input(text.0.to_string().into_bytes());
        });
    }

    fn send_keystroke(&mut self, text: &SendKeystroke, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(keystroke) = Keystroke::parse_with_os(&text.0, cx.platform_info().os).log_err()
        {
            self.clear_bell(cx);
            self.blink_manager.update(cx, BlinkManager::pause_blinking);
            self.process_keystroke(&keystroke, cx);
        }
    }

    fn dispatch_context(&self, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("Terminal");

        if self.terminal.read(cx).vi_mode_enabled() {
            dispatch_context.add("vi_mode");
        }

        let mode = self.terminal.read(cx).last_content.mode;
        dispatch_context.set(
            "screen",
            if mode.contains(Modes::ALT_SCREEN) {
                "alt"
            } else {
                "normal"
            },
        );

        if mode.contains(Modes::APP_CURSOR) {
            dispatch_context.add("DECCKM");
        }
        if mode.contains(Modes::APP_KEYPAD) {
            dispatch_context.add("DECPAM");
        } else {
            dispatch_context.add("DECPNM");
        }
        if mode.contains(Modes::SHOW_CURSOR) {
            dispatch_context.add("DECTCEM");
        }
        if mode.contains(Modes::LINE_WRAP) {
            dispatch_context.add("DECAWM");
        }
        if mode.contains(Modes::ORIGIN) {
            dispatch_context.add("DECOM");
        }
        if mode.contains(Modes::INSERT) {
            dispatch_context.add("IRM");
        }
        //LNM is apparently the name for this. https://vt100.net/docs/vt510-rm/LNM.html
        if mode.contains(Modes::LINE_FEED_NEW_LINE) {
            dispatch_context.add("LNM");
        }
        if mode.contains(Modes::FOCUS_IN_OUT) {
            dispatch_context.add("report_focus");
        }
        if mode.contains(Modes::ALTERNATE_SCROLL) {
            dispatch_context.add("alternate_scroll");
        }
        if mode.contains(Modes::BRACKETED_PASTE) {
            dispatch_context.add("bracketed_paste");
        }
        if mode.intersects(Modes::MOUSE_MODE) {
            dispatch_context.add("any_mouse_reporting");
        }
        {
            let mouse_reporting = if mode.contains(Modes::MOUSE_REPORT_CLICK) {
                "click"
            } else if mode.contains(Modes::MOUSE_DRAG) {
                "drag"
            } else if mode.contains(Modes::MOUSE_MOTION) {
                "motion"
            } else {
                "off"
            };
            dispatch_context.set("mouse_reporting", mouse_reporting);
        }
        {
            let format = if mode.contains(Modes::SGR_MOUSE) {
                "sgr"
            } else if mode.contains(Modes::UTF8_MOUSE) {
                "utf8"
            } else {
                "normal"
            };
            dispatch_context.set("mouse_format", format);
        };

        if self.terminal.read(cx).last_content.selection.is_some() {
            dispatch_context.add("selection");
        }

        dispatch_context
    }

    fn set_terminal(
        &mut self,
        terminal: Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, self.workspace.clone(), window, cx);
        self.terminal = terminal;
    }

    fn rerun_button(&self, task: &TaskState) -> Option<IconButton> {
        if self.read_only || !task.spawned_task.show_rerun {
            return None;
        }

        let task_id = task.spawned_task.id.clone();
        Some(
            IconButton::new("rerun-icon", IconName::Rerun)
                .icon_size(IconSize::Small)
                .size(ButtonSize::Compact)
                .icon_color(Color::Default)
                .shape(ui::IconButtonShape::Square)
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(i18n::t!("e43acd588110694c"), &RerunTask, cx)
                })
                .on_click(move |_, window, cx| {
                    window.dispatch_action(Box::new(terminal_rerun_override(&task_id)), cx);
                }),
        )
    }
}

fn terminal_rerun_override(task: &TaskId) -> zed_actions::Rerun {
    zed_actions::Rerun {
        task_id: Some(task.0.clone()),
        allow_concurrent_runs: Some(true),
        use_new_terminal: Some(false),
        reevaluate_context: false,
    }
}

fn subscribe_for_terminal_events(
    terminal: &Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) -> Vec<Subscription> {
    let terminal_subscription = cx.observe(terminal, |_, _, cx| cx.notify());
    let mut previous_cwd = None;
    let terminal_events_subscription = cx.subscribe_in(
        terminal,
        window,
        move |terminal_view, terminal, event, window, cx| {
            let current_cwd = terminal.read(cx).working_directory();
            if current_cwd != previous_cwd {
                previous_cwd = current_cwd;
                terminal_view.needs_serialize = true;
            }

            match event {
                Event::InputControlTaken => {
                    if let Some(workspace) = terminal_view.workspace.upgrade() {
                        let toast = notifications::status_toast::StatusToast::new(
                            i18n::t!("75a14bfa6851176f"),
                            cx,
                            |toast, _| toast.dismiss_after(std::time::Duration::from_millis(1500)),
                        );
                        workspace
                            .update(cx, |workspace, cx| workspace.toggle_status_toast(toast, cx));
                    }
                    cx.emit(ItemEvent::UpdateTab);
                }
                Event::Wakeup => {
                    if terminal.read(cx).is_remote_terminal()
                        && terminal_view.port_detection_task.is_none()
                    {
                        // Output arrives per streamed frame. Coalesce the scan of
                        // the last lines and the project roots into one trailing
                        // check instead of running it on every frame.
                        let terminal = terminal.downgrade();
                        terminal_view.port_detection_task =
                            Some(cx.spawn_in(window, async move |terminal_view, cx| {
                                cx.background_executor()
                                    .timer(PORT_DETECTION_DEBOUNCE)
                                    .await;
                                terminal_view
                                    .update_in(cx, |terminal_view, _, cx| {
                                        terminal_view.port_detection_task = None;
                                        let Some(terminal) = terminal.upgrade() else {
                                            return;
                                        };
                                        let output =
                                            terminal.read(cx).last_n_non_empty_lines(12).join("\n");
                                        let Some(project) = terminal_view.project.upgrade() else {
                                            return;
                                        };
                                        let Some(workspace) = terminal_view.workspace.upgrade()
                                        else {
                                            return;
                                        };
                                        let Some(terminal_panel) =
                                            workspace.read(cx).panel::<TerminalPanel>(cx)
                                        else {
                                            return;
                                        };
                                        terminal_panel.update(cx, |terminal_panel, cx| {
                                            terminal_panel.detect_ports(&output, project, cx);
                                        });
                                    })
                                    .log_err();
                            }));
                    }
                    cx.notify();
                    terminal_view.refresh_terminal_activity(window, cx);
                    window.invalidate_character_coordinates();
                    cx.emit(Event::Wakeup);
                    cx.emit(ItemEvent::UpdateTab);
                    cx.emit(SearchEvent::MatchesInvalidated);
                }

                Event::OutputReplaced => {
                    terminal_view.hover = None;
                    terminal_view.hover_tooltip_update = Task::ready(());
                    terminal_view.scroll_top = Pixels::ZERO;
                    terminal_view.scroll_handle.future_display_offset.set(None);
                    terminal_view.scroll_handle.update(terminal.read(cx));
                    terminal_view.block_below_cursor = None;
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::MatchesInvalidated);
                    cx.emit(SearchEvent::ActiveMatchChanged);
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();
                }

                Event::Bell => {
                    terminal_view.has_bell = true;
                    if let TerminalBell::System = TerminalSettings::get_global(cx).bell {
                        window.play_system_bell();
                    }
                    cx.emit(Event::Wakeup);
                }

                Event::BlinkChanged(blinking) => {
                    terminal_view.blinking_terminal_enabled = *blinking;

                    // If in terminal-controlled mode and focused, update blink manager
                    if matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::TerminalControlled
                    ) && terminal_view.focus_handle.is_focused(window)
                    {
                        terminal_view.blink_manager.update(cx, |manager, cx| {
                            if *blinking {
                                manager.enable(cx);
                            } else {
                                manager.disable(cx);
                            }
                        });
                    }
                }

                Event::TitleChanged => {
                    cx.emit(ItemEvent::UpdateTab);
                }

                Event::NewNavigationTarget(maybe_navigation_target) => {
                    match maybe_navigation_target
                        .as_ref()
                        .zip(terminal.read(cx).last_content.last_hovered_word.as_ref())
                    {
                        Some((MaybeNavigationTarget::Url(url), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = Some(HoverTarget {
                                    tooltip: url.clone(),
                                    hovered_word: hovered_word.clone(),
                                });
                                terminal_view.hover_tooltip_update = Task::ready(());
                                cx.notify();
                            }
                        }
                        Some((MaybeNavigationTarget::PathLike(path_like_target), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = None;
                                terminal_view.hover_tooltip_update = hover_path_like_target(
                                    &workspace,
                                    hovered_word.clone(),
                                    path_like_target,
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                        None => {
                            terminal_view.hover = None;
                            terminal_view.hover_tooltip_update = Task::ready(());
                            cx.notify();
                        }
                    }
                }

                Event::Open(maybe_navigation_target) => match maybe_navigation_target {
                    MaybeNavigationTarget::Url(url) => cx.open_url(url),
                    MaybeNavigationTarget::PathLike(path_like_target) => open_path_like_target(
                        &workspace,
                        terminal_view,
                        path_like_target,
                        window,
                        cx,
                    ),
                },
                Event::BreadcrumbsChanged => {
                    // The tab label follows the title reported by the program.
                    cx.emit(ItemEvent::UpdateTab);
                    cx.emit(ItemEvent::UpdateBreadcrumbs);
                }
                Event::WorkingDirectoryDetected(path) => {
                    // Only the terminal the user is actively typing in moves
                    // the project panel; background terminals reporting their
                    // cwd (e.g. after a long-running command) must not.
                    if terminal_view.focus_handle.is_focused(window)
                        && let Some(project) = terminal_view.project.upgrade()
                    {
                        let path = path.clone();
                        project.update(cx, |_, cx| {
                            cx.emit(project::Event::RevealPathInProjectPanel(path));
                        });
                    }
                }
                Event::CloseTerminal => cx.emit(ItemEvent::CloseItem),
                Event::SelectionsChanged => {
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::ActiveMatchChanged)
                }
            }
        },
    );
    vec![terminal_subscription, terminal_events_subscription]
}

fn regex_search_for_query(query: &SearchQuery) -> Option<Search> {
    let str = query.as_str();
    if query.is_regex() {
        if str == "." {
            return None;
        }
        Search::new(str)
    } else {
        Search::new(&regex::escape(str))
    }
}

#[derive(Default)]
struct TerminalScrollbarSettingsWrapper;

impl ScrollbarVisibility for TerminalScrollbarSettingsWrapper {
    fn visibility(&self, cx: &App) -> scrollbars::ShowScrollbar {
        TerminalSettings::get_global(cx)
            .scrollbar
            .show
            .map(ui_scrollbar_settings_from_raw)
            .unwrap_or_else(|| EditorSettings::get_global(cx).scrollbar.show)
    }
}

impl TerminalView {
    /// Attempts to process a keystroke in the terminal. Returns true if handled.
    ///
    /// In vi mode, explicitly triggers a re-render because vi navigation (like j/k)
    /// updates the cursor locally without sending data to the shell, so there's no
    /// shell output to automatically trigger a re-render.
    fn process_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        if self.read_only && !self.terminal.read(cx).vi_mode_enabled() {
            return false;
        }
        let (handled, vi_mode_enabled) = self.terminal.update(cx, |term, cx| {
            (
                term.try_keystroke(keystroke, TerminalSettings::get_global(cx).option_as_meta),
                term.vi_mode_enabled(),
            )
        });

        if handled && vi_mode_enabled {
            cx.notify();
        }

        handled
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_bell(cx);
        self.pause_cursor_blinking(window, cx);

        if event.prefer_character_input
            && event.keystroke.key_char.is_some()
            && !self.terminal.read(cx).vi_mode_enabled()
        {
            return;
        }

        if self.process_keystroke(&event.keystroke, cx) {
            cx.stop_propagation();
        }
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _| {
            terminal.set_cursor_shape(self.cursor_shape);
            if !self.read_only {
                terminal.focus_in();
            }
        });

        let should_blink = match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };

        if should_blink {
            self.blink_manager.update(cx, BlinkManager::enable);
        }

        let terminal_id = cx.entity_id();
        TerminalNotificationStack::global(cx).update(cx, |stack, cx| {
            stack.dismiss_for_terminal(terminal_id, cx);
        });

        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn focus_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::disable);
        self.terminal.update(cx, |terminal, _| {
            if !self.read_only {
                terminal.focus_out();
            }
            terminal.set_cursor_shape(CursorShape::Hollow);
        });
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // TODO: this should be moved out of render
        self.scroll_handle.update(self.terminal.read(cx));

        if let Some(new_display_offset) = self.scroll_handle.future_display_offset.take() {
            self.terminal.update(cx, |term, _| {
                let delta = new_display_offset as i32 - term.last_content.display_offset as i32;
                match delta.cmp(&0) {
                    cmp::Ordering::Greater => term.scroll_up_by(delta as usize),
                    cmp::Ordering::Less => term.scroll_down_by(-delta as usize),
                    cmp::Ordering::Equal => {}
                }
            });
        }

        let terminal_handle = self.terminal.clone();
        let terminal_view_handle = cx.entity();

        let focused = self.focus_handle.is_focused(window);
        let content_mode = self.content_mode(window, cx);
        let content_corner_radii = self.content_background_corner_radii(&content_mode, cx);

        div()
            .id("terminal-view")
            .size_full()
            .relative()
            .track_focus(&self.focus_handle(cx))
            .key_context(self.dispatch_context(cx))
            .on_action(cx.listener(TerminalView::move_to_new_window))
            .on_action(cx.listener(TerminalView::freeze_to_new_window))
            .on_action(cx.listener(TerminalView::host_terminal))
            .on_action(cx.listener(TerminalView::take_hosted_terminal_control))
            .on_action(cx.listener(TerminalView::detach_hosted_terminal))
            .on_action(cx.listener(TerminalView::terminate_hosted_terminal))
            .on_action(cx.listener(TerminalView::send_text))
            .on_action(cx.listener(TerminalView::send_keystroke))
            .on_action(cx.listener(TerminalView::copy))
            .on_action(cx.listener(TerminalView::editor_copy))
            .on_action(cx.listener(TerminalView::paste))
            .on_action(cx.listener(TerminalView::editor_paste))
            .on_action(cx.listener(TerminalView::paste_text))
            .on_action(cx.listener(TerminalView::clear))
            .on_action(cx.listener(TerminalView::scroll_line_up))
            .on_action(cx.listener(TerminalView::scroll_line_down))
            .on_action(cx.listener(TerminalView::scroll_page_up))
            .on_action(cx.listener(TerminalView::scroll_page_down))
            .on_action(cx.listener(TerminalView::scroll_to_top))
            .on_action(cx.listener(TerminalView::scroll_to_bottom))
            .on_action(cx.listener(TerminalView::toggle_vi_mode))
            .on_action(cx.listener(TerminalView::show_character_palette))
            .on_action(cx.listener(TerminalView::select_all))
            .on_action(cx.listener(TerminalView::rerun_task))
            .on_action(cx.listener(TerminalView::rename_terminal))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if !this
                        .terminal
                        .read(cx)
                        .mouse_mode(event.modifiers.shift, this.mouse_input_mode())
                    {
                        let had_selection = this.terminal.read(cx).last_content.selection.is_some();
                        if !had_selection {
                            this.terminal.update(cx, |terminal, _| {
                                terminal.select_word_at_event_position(event);
                            });
                        }
                        let has_selection = !had_selection
                            || this
                                .terminal
                                .read(cx)
                                .last_content
                                .selection_text
                                .as_ref()
                                .is_some_and(|text| !text.is_empty());
                        this.deploy_context_menu(event.position, has_selection, window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(
                // TODO: Oddly this wrapper div is needed for TerminalElement to not steal events from the context menu
                div()
                    .id("terminal-view-container")
                    .size_full()
                    .bg(cx.theme().colors().editor_background)
                    .when_some(self.background_corner_radii, |this, radii| {
                        this.rounded_tl(radii.top_left)
                            .rounded_tr(radii.top_right)
                            .rounded_bl(radii.bottom_left)
                            .rounded_br(radii.bottom_right)
                    })
                    .child(
                        div()
                            .size_full()
                            .pt(self.content_top_padding)
                            .bg(cx.theme().colors().terminal_background)
                            .rounded_tl(content_corner_radii.top_left)
                            .rounded_tr(content_corner_radii.top_right)
                            .rounded_bl(content_corner_radii.bottom_left)
                            .rounded_br(content_corner_radii.bottom_right)
                            .child(TerminalElement::new(
                                terminal_handle,
                                terminal_view_handle,
                                self.workspace.clone(),
                                self.focus_handle.clone(),
                                focused,
                                self.should_show_cursor(focused, cx),
                                self.block_below_cursor.clone(),
                                self.mode.clone(),
                            )),
                    )
                    .when(content_mode.is_scrollable(), |div| {
                        let colors = cx.theme().colors();
                        div.custom_scrollbars(
                            Scrollbars::for_settings::<TerminalScrollbarSettingsWrapper>()
                                .show_along(ScrollAxes::Vertical)
                                .with_stable_track_along(
                                    ScrollAxes::Vertical,
                                    colors.editor_background,
                                )
                                .tracked_scroll_handle(&self.scroll_handle),
                            window,
                            cx,
                        )
                    }),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Item for TerminalView {
    type Event = ItemEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        self.read_only.then(|| Icon::new(IconName::Lock))
    }

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        if self.read_only {
            return Some(TabTooltipContent::Text(i18n::t!("b0ea78e84b6e39d4").into()));
        }
        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let terminal = self.terminal().read(cx);
            let title = self.display_title(false, cx);
            let pid = terminal.pid_getter()?.fallback_pid();
            let activity = self.terminal_activity_description();

            move |_, _| {
                v_flex()
                    .gap_1()
                    .child(Label::new(title.clone()))
                    .child(h_flex().flex_grow_1().child(Divider::horizontal()))
                    .child(
                        Label::new(i18n::t_args!("2dafbd603762b3e7", pid))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .child(
                        Label::new(activity)
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let title = self.display_title(true, cx);
        let terminal = self.terminal().read(cx);

        let (icon, icon_color, rerun_button) = match terminal.task() {
            Some(terminal_task) => match &terminal_task.status {
                TaskStatus::Running => (
                    IconName::PlayFilled,
                    Color::Disabled,
                    self.rerun_button(terminal_task),
                ),
                TaskStatus::Unknown => (
                    IconName::Warning,
                    Color::Warning,
                    self.rerun_button(terminal_task),
                ),
                TaskStatus::Completed { success } => {
                    let rerun_button = self.rerun_button(terminal_task);

                    if *success {
                        (IconName::Check, Color::Success, rerun_button)
                    } else {
                        (IconName::XCircle, Color::Error, rerun_button)
                    }
                }
            },
            None => (IconName::Terminal, Color::Muted, None),
        };

        let self_handle = self.self_handle.clone();
        let activity_indicator_color = match self.terminal_activity {
            TerminalActivity::Active => Color::Success.color(cx).opacity(0.55),
            TerminalActivity::Idle => Color::Warning.color(cx).opacity(0.55),
        };
        let hosted_badge = self.hosted.then(|| {
            let controls_input = terminal.remote_controls_input();
            let description = if controls_input {
                i18n::t!("6855143c078434ab")
            } else {
                i18n::t!("f52cc51406d6ba95")
            };
            (
                if controls_input {
                    Color::Accent
                } else {
                    Color::Muted
                },
                description,
            )
        });
        h_flex()
            .gap_1()
            .group("term-tab-icon")
            .when(!params.selected, |this| {
                this.track_focus(&self.focus_handle)
            })
            .on_action(move |action: &RenameTerminal, window, cx| {
                self_handle
                    .update(cx, |this, cx| this.rename_terminal(action, window, cx))
                    .ok();
            })
            .on_action({
                let self_handle = self.self_handle.clone();
                move |action: &HostTerminal, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.host_terminal(action, window, cx))
                        .ok();
                }
            })
            .on_action({
                let self_handle = self.self_handle.clone();
                move |action: &TakeHostedTerminalControl, window, cx| {
                    self_handle
                        .update(cx, |this, cx| {
                            this.take_hosted_terminal_control(action, window, cx)
                        })
                        .ok();
                }
            })
            .on_action({
                let self_handle = self.self_handle.clone();
                move |action: &DetachHostedTerminal, window, cx| {
                    self_handle
                        .update(cx, |this, cx| {
                            this.detach_hosted_terminal(action, window, cx)
                        })
                        .ok();
                }
            })
            .on_action({
                let self_handle = self.self_handle.clone();
                move |action: &TerminateHostedTerminal, window, cx| {
                    self_handle
                        .update(cx, |this, cx| {
                            this.terminate_hosted_terminal(action, window, cx)
                        })
                        .ok();
                }
            })
            .when_some(hosted_badge, |this, (color, description)| {
                this.child(
                    div()
                        .id("terminal-hosted-indicator")
                        .flex_shrink_0()
                        .tooltip(Tooltip::text(description))
                        .child(
                            Icon::new(IconName::Cloud)
                                .size(IconSize::XSmall)
                                .color(color),
                        ),
                )
            })
            .when(!self.read_only, |this| {
                this.child(
                    div()
                        .id("terminal-activity-indicator")
                        .flex_shrink_0()
                        .size(rems_from_px(6_f32))
                        .rounded_full()
                        .bg(activity_indicator_color)
                        .tooltip(Tooltip::text(self.terminal_activity_description())),
                )
            })
            .child(
                h_flex()
                    .group("term-tab-icon")
                    .child(
                        div()
                            .when(rerun_button.is_some(), |this| {
                                this.hover(|style| style.invisible().w_0())
                            })
                            .child(Icon::new(icon).color(icon_color)),
                    )
                    .when_some(rerun_button, |this, rerun_button| {
                        this.child(
                            div()
                                .absolute()
                                .visible_on_hover("term-tab-icon")
                                .child(rerun_button),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .child(
                        Label::new(title)
                            .single_line()
                            .color(params.text_color())
                            .when(self.is_renaming(), |this| this.alpha(0.)),
                    )
                    .when_some(self.rename_editor.clone(), |this, editor| {
                        let self_handle = self.self_handle.clone();
                        let self_handle_cancel = self.self_handle.clone();
                        this.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .child(editor)
                                .on_action(move |_: &menu::Confirm, window, cx| {
                                    self_handle
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(true, window, cx)
                                        })
                                        .ok();
                                })
                                .on_action(move |_: &menu::Cancel, window, cx| {
                                    self_handle_cancel
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(false, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    }),
            )
            .into_any()
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        self.display_title(detail == 0, cx).into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn handle_drop(
        &self,
        active_pane: &Pane,
        dropped: &dyn Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.read_only {
            return false;
        }
        let Some(project) = self.project.upgrade() else {
            return false;
        };

        if let Some(paths) = dropped.downcast_ref::<ExternalPaths>() {
            let is_local = project.read(cx).is_local();
            if is_local {
                self.add_paths_to_terminal(paths.paths(), window, cx);
                return true;
            }

            return false;
        } else if let Some(tab) = dropped.downcast_ref::<DraggedTab>() {
            let Some(self_handle) = self.self_handle.upgrade() else {
                return false;
            };

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            let Some(this_pane) = workspace.read(cx).pane_for(&self_handle) else {
                return false;
            };

            let item = if tab.pane == this_pane {
                active_pane.item_for_index(tab.ix)
            } else {
                tab.pane.read(cx).item_for_index(tab.ix)
            };

            let Some(item) = item else {
                return false;
            };

            if item.downcast::<TerminalView>().is_some() {
                let Some(split_direction) = active_pane.drag_split_direction() else {
                    return false;
                };

                let Some(terminal_panel) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
                    return false;
                };

                if !terminal_panel.read(cx).center.panes().contains(&&this_pane) {
                    return false;
                }

                let source = tab.pane.clone();
                let item_id_to_move = item.item_id();
                let is_zoomed = {
                    let terminal_panel = terminal_panel.read(cx);
                    if terminal_panel.active_pane == this_pane {
                        active_pane.is_zoomed()
                    } else {
                        terminal_panel.active_pane.read(cx).is_zoomed()
                    }
                };

                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                // Defer the split operation to avoid re-entrancy panic.
                // The pane may be the one currently being updated, so we cannot
                // call mark_positions (via split) synchronously.
                window
                    .spawn(cx, async move |cx| {
                        cx.update(|window, cx| {
                            let Ok(new_pane) = terminal_panel.update(cx, |terminal_panel, cx| {
                                let new_pane = terminal_panel::new_terminal_pane(
                                    workspace, project, is_zoomed, window, cx,
                                );
                                terminal_panel.apply_tab_bar_buttons(&new_pane, cx);
                                terminal_panel.center.split(
                                    &this_pane,
                                    &new_pane,
                                    split_direction,
                                    cx,
                                );
                                anyhow::Ok(new_pane)
                            }) else {
                                return;
                            };

                            let Some(new_pane) = new_pane.log_err() else {
                                return;
                            };

                            workspace::move_item(
                                &source,
                                &new_pane,
                                item_id_to_move,
                                new_pane.read(cx).active_item_index(),
                                true,
                                window,
                                cx,
                            );
                        })
                        .ok();
                    })
                    .detach();

                return true;
            } else {
                if let Some(project_path) = item.project_path(cx)
                    && let Some(path) = project.read(cx).absolute_path(&project_path, cx)
                {
                    self.add_paths_to_terminal(&[path], window, cx);
                    return true;
                }
            }

            return false;
        } else if let Some(selection) = dropped.downcast_ref::<DraggedSelection>() {
            let project = project.read(cx);
            let paths = selection
                .items()
                .map(|selected_entry| selected_entry.entry_id)
                .filter_map(|entry_id| project.path_for_entry(entry_id, cx))
                .filter_map(|project_path| project.absolute_path(&project_path, cx))
                .collect::<Vec<_>>();

            if !paths.is_empty() {
                self.add_paths_to_terminal(&paths, window, cx);
            }

            return true;
        } else if let Some(&entry_id) = dropped.downcast_ref::<ProjectEntryId>() {
            let project = project.read(cx);
            if let Some(path) = project
                .path_for_entry(entry_id, cx)
                .and_then(|project_path| project.absolute_path(&project_path, cx))
            {
                self.add_paths_to_terminal(&[path], window, cx);
            }

            return true;
        }

        false
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn gpui::Action>)> {
        let mut actions: Vec<(SharedString, Box<dyn gpui::Action>)> = vec![
            (
                i18n::t!("5bb989a4055b9268").into(),
                Box::new(MoveTerminalToNewWindow),
            ),
            (
                i18n::t!("ac61fa98bfca49c9").into(),
                Box::new(FreezeTerminalToNewWindow),
            ),
        ];
        if self.terminal.read(cx).task().is_none() {
            actions.push(("Rename".into(), Box::new(RenameTerminal)));
        }
        let hosted_actions = self.hosted_terminal_actions(cx);
        if hosted_actions.can_host {
            actions.push((i18n::t!("69178944fb4ed4a8").into(), Box::new(HostTerminal)));
        }
        if hosted_actions.can_manage {
            actions.push((
                i18n::t!("bf8e704f7a487c42").into(),
                Box::new(DetachHostedTerminal),
            ));
            actions.push((
                i18n::t!("2407c7a65bb97428").into(),
                Box::new(TerminateHostedTerminal),
            ));
        }
        actions
    }

    fn can_detach_to_new_window(&self) -> bool {
        true
    }

    fn detach_to_new_window(
        &mut self,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        Self::schedule_detach_to_new_window(cx.entity(), source_pane, window, cx);
        true
    }

    fn detach_to_window(
        &mut self,
        target_window: gpui::AnyWindowHandle,
        source_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        Self::schedule_detach_to_window(cx.entity(), target_window, source_pane, window, cx);
        true
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let Ok(terminal) = self.project.update(cx, |project, cx| {
            let cwd = project
                .active_project_directory(cx)
                .map(|it| it.to_path_buf());
            project.clone_terminal(self.terminal(), cx, cwd)
        }) else {
            return Task::ready(None);
        };
        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal.await.log_err()?;
            this.update_in(cx, |this, window, cx| {
                cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        this.workspace.clone(),
                        workspace_id,
                        this.project.clone(),
                        window,
                        cx,
                    )
                })
            })
            .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        match self.terminal.read(cx).task() {
            Some(task) => task.status == TaskStatus::Running,
            None => self.has_bell(),
        }
    }

    fn has_conflict(&self, _cx: &App) -> bool {
        false
    }

    fn can_save_as(&self, _cx: &App) -> bool {
        false
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if self.show_breadcrumbs && !self.terminal().read(cx).breadcrumb_text.trim().is_empty() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        Some((
            vec![HighlightedText {
                text: self.terminal().read(cx).breadcrumb_text.clone().into(),
                highlights: vec![],
            }],
            None,
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal().read(cx).task().is_none() {
            if let Some((new_id, old_id)) = workspace.database_id().zip(self.workspace_id) {
                log::debug!(
                    "Updating workspace id for the terminal, old: {old_id:?}, new: {new_id:?}",
                );
                let db = TerminalDb::global(cx);
                let entity_id = cx.entity_id().as_u64();
                cx.background_spawn(async move {
                    db.update_workspace_id(new_id, old_id, entity_id).await
                })
                .detach();
            }
            self.workspace_id = workspace.database_id();
        }
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl SerializableItem for TerminalView {
    fn serialized_item_kind() -> &'static str {
        "Terminal"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = TerminalDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "terminals", &db, cx)
    }

    fn serialize(
        &mut self,
        _workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let terminal = self.terminal().read(cx);
        if terminal.task().is_some() {
            return None;
        }

        if !self.needs_serialize {
            return None;
        }

        let workspace_id = self.workspace_id?;
        let cwd = terminal.working_directory();
        let custom_title = self.custom_title.clone();
        let hosted_session_id = self.hosted_session_id.clone();
        self.needs_serialize = false;

        let db = TerminalDb::global(cx);
        Some(cx.background_spawn(async move {
            if let Some(cwd) = cwd {
                db.save_working_directory(item_id, workspace_id, cwd)
                    .await?;
            }
            db.save_custom_title(item_id, workspace_id, custom_title)
                .await?;
            db.save_hosted_session_id(item_id, workspace_id, hosted_session_id)
                .await?;
            Ok(())
        }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        self.needs_serialize
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let (cwd, custom_title, hosted_session_id) = cx
                .update(|_window, cx| {
                    let db = TerminalDb::global(cx);
                    let from_db = db
                        .get_working_directory(item_id, workspace_id)
                        .log_err()
                        .flatten();
                    let cwd = if from_db
                        .as_ref()
                        .is_some_and(|from_db| !from_db.as_os_str().is_empty())
                    {
                        from_db
                    } else {
                        workspace
                            .upgrade()
                            .and_then(|workspace| default_working_directory(workspace.read(cx), cx))
                    };
                    let custom_title = db
                        .get_custom_title(item_id, workspace_id)
                        .log_err()
                        .flatten()
                        .filter(|title| !title.trim().is_empty());
                    let hosted_session_id = db
                        .get_hosted_session_id(item_id, workspace_id)
                        .log_err()
                        .flatten();
                    (cwd, custom_title, hosted_session_id)
                })
                .ok()
                .unwrap_or((None, None, None));

            // A hosted terminal is restored by reattaching the running remote
            // session. If it no longer exists, fall back to a fresh shell so the
            // tab is still usable, and the hosted reference is dropped.
            let restored = match hosted_session_id {
                Some(session_id) => project
                    .update(cx, |project, cx| {
                        project.attach_hosted_terminal(
                            project.hosted_terminal_root(cx).unwrap_or_default(),
                            session_id,
                            cx,
                        )
                    })
                    .await
                    .ok(),
                None => None,
            };
            let (terminal, hosted) = match restored {
                Some((terminal, session_id, controls_input)) => {
                    (terminal, Some((session_id, controls_input)))
                }
                None => (
                    project
                        .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                        .await?,
                    None,
                ),
            };
            cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace,
                        Some(workspace_id),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    if custom_title.is_some() {
                        view.custom_title = custom_title;
                    }
                    if let Some((session_id, controls_input)) = hosted {
                        view.hosted = true;
                        view.hosted_session_id = Some(session_id);
                        view.terminal.update(cx, |terminal, _| {
                            terminal.set_remote_controls_input(controls_input);
                        });
                    }
                    view
                })
            })
        })
    }
}

impl SearchableItem for TerminalView {
    type Match = Range;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: false,
            word: false,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    /// Clear stored matches
    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.terminal().update(cx, |term, _| term.matches.clear())
    }

    /// Store matches returned from find_matches somewhere for rendering
    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        _active_match_index: Option<usize>,
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.matches = matches.to_vec())
    }

    /// Returns the selection content to pre-load into this search
    fn query_suggestion(
        &mut self,
        _seed_query_override: Option<SeedQuerySetting>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.terminal()
            .read(cx)
            .last_content
            .selection_text
            .clone()
            .unwrap_or_default()
    }

    /// Focus match at given index into the Vec of matches
    fn activate_match(
        &mut self,
        index: usize,
        _: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.activate_match(index));
        cx.notify();
    }

    /// Add selections for all matches given.
    fn select_matches(
        &mut self,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.select_matches(matches));
        cx.notify();
    }

    /// Get all of the matches for this query, should be done on the background
    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        if let Some(s) = regex_search_for_query(&query) {
            self.terminal()
                .update(cx, |term, cx| term.find_matches(s, cx))
        } else {
            Task::ready(vec![])
        }
    }

    /// Reports back to the search toolbar what the active match should be (the selection)
    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        // Selection head might have a value if there's a selection that isn't
        // associated with a match. Therefore, if there are no matches, we should
        // report None, no matter the state of the terminal

        if !matches.is_empty() {
            if let Some(selection_head) = self.terminal().read(cx).selection_head {
                // If selection head is contained in a match. Return that match
                match direction {
                    Direction::Prev => {
                        // If no selection before selection head, return the first match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() < selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(0),
                        )
                    }
                    Direction::Next => {
                        // If no selection after selection head, return the last match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() > selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(matches.len().saturating_sub(1)),
                        )
                    }
                }
            } else {
                // Matches found but no active selection, return the first last one (closest to cursor)
                Some(matches.len().saturating_sub(1))
            }
        } else {
            None
        }
    }
    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        // Replacement is not supported in terminal view, so this is a no-op.
    }
}

/// Gets the working directory for the given workspace, respecting the user's settings.
/// Falls back to home directory when no project directory is available.
///
/// For remote projects, local-only resolution (home dir fallback, shell expansion,
/// local `is_dir` checks) is skipped -- returning `None` lets the remote shell
/// open in the remote user's home directory by default.
pub fn default_working_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let is_remote = workspace.project().read(cx).is_remote();
    let directory = match &TerminalSettings::get_global(cx).working_directory {
        WorkingDirectory::CurrentFileDirectory => workspace
            .project()
            .read(cx)
            .active_entry_directory(cx)
            .or_else(|| current_project_directory(workspace, cx)),
        WorkingDirectory::CurrentProjectDirectory => current_project_directory(workspace, cx),
        WorkingDirectory::FirstProjectDirectory => first_project_directory(workspace, cx),
        WorkingDirectory::AlwaysHome => None,
        WorkingDirectory::Always { directory } if !is_remote => shellexpand::full(directory)
            .ok()
            .map(|dir| Path::new(&dir.to_string()).to_path_buf())
            .filter(|dir| dir.is_dir()),
        WorkingDirectory::Always { .. } => None,
    };

    if is_remote {
        directory
    } else {
        directory.or_else(dirs::home_dir)
    }
}

fn current_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    workspace
        .project()
        .read(cx)
        .active_project_directory(cx)
        .as_deref()
        .map(Path::to_path_buf)
        .or_else(|| first_project_directory(workspace, cx))
}

///Gets the first project's home directory, or the home directory
fn first_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let worktree = workspace.worktrees(cx).next()?.read(cx);
    let worktree_path = worktree.abs_path();
    if worktree.root_entry()?.is_dir() {
        Some(worktree_path.to_path_buf())
    } else {
        // If worktree is a file, return its parent directory
        worktree_path.parent().map(|p| p.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal, VisualTestContext};
    use project::{Entry, Project, ProjectPath, Worktree};
    use remote::RemoteClient;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};
    use util::paths::PathStyle;
    use util::rel_path::RelPath;
    use workspace::item::test::{TestItem, TestProjectItem};
    use workspace::{AppState, MultiWorkspace, SelectedEntry};

    fn expected_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&shlex::try_quote(path.to_str().unwrap()).unwrap());
        }
        text.push(' ');
        text
    }

    fn assert_drop_writes_to_terminal(
        pane: &Entity<Pane>,
        terminal_view_index: usize,
        terminal: &Entity<Terminal>,
        dropped: &dyn Any,
        expected_text: &str,
        window: &mut Window,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let _ = terminal.update(cx, |terminal, _| terminal.take_input_log());

        let handled = pane.update(cx, |pane, cx| {
            pane.item_for_index(terminal_view_index)
                .unwrap()
                .handle_drop(pane, dropped, window, cx)
        });
        assert!(handled, "handle_drop should return true for {:?}", dropped);

        let mut input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected exactly one write to terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(written, expected_text);
    }

    #[test]
    fn local_clipboard_image_is_written_to_a_temporary_file() {
        let path = create_local_temporary_clipboard_file("clipboard-image.png", b"image-bytes")
            .expect("temporary clipboard file");
        assert_eq!(
            std::fs::read(&path).expect("read temporary file"),
            b"image-bytes"
        );
        assert_eq!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("png")
        );
        std::fs::remove_file(path).expect("remove temporary file");
    }

    #[test]
    fn local_clipboard_file_name_rejects_directories() {
        let error = create_local_temporary_clipboard_file("../private.png", b"image")
            .expect_err("path traversal must be rejected");
        assert!(error.to_string().contains("文件名无效"));
    }

    // DEC private mode 1049: a program writes this to enter the alternate screen buffer.
    const ENTER_ALT_SCREEN: &[u8] = b"\x1b[?1049h";

    // CSI `1;2A` = cursor-up with the xterm Shift modifier (`1 + 1` for Shift).
    const SHIFT_UP_ESCAPE: &[u8] = b"\x1b[1;2A";

    #[gpui::test]
    async fn terminal_tab_activity_indicator_follows_program_output(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        cx.update(|window, cx| {
            let _ = window.draw(cx);
            terminal_view.update(cx, |terminal_view, _| {
                assert_eq!(
                    terminal_view.terminal_activity,
                    TerminalActivity::Idle,
                    "a terminal without any output must report idle"
                );
            });
        });
        cx.run_until_parked();

        cx.update(|_window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"agent output\n", cx);
            });
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            terminal_view.update(cx, |terminal_view, _| {
                assert_eq!(
                    terminal_view.terminal_activity,
                    TerminalActivity::Active,
                    "fresh program output must mark the terminal active"
                );
            });
        });

        cx.executor()
            .advance_clock(TERMINAL_ACTIVITY_IDLE_DELAY + Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            terminal_view.update(cx, |terminal_view, _| {
                assert_eq!(
                    terminal_view.terminal_activity,
                    TerminalActivity::Idle,
                    "the terminal must fall back to idle after the idle delay"
                );
            });
        });

        cx.update(|_window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"more output\n", cx);
            });
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            terminal_view.update(cx, |terminal_view, _| {
                assert_eq!(
                    terminal_view.terminal_activity,
                    TerminalActivity::Active,
                    "output after an idle period must turn the indicator active again"
                );
            });
        });

        cx.run_until_parked();
    }

    /// Simulates a terminal that keeps producing output for `seconds`.
    fn run_terminal_for(terminal: &Entity<Terminal>, seconds: u64, cx: &mut TestAppContext) {
        for _ in 0..seconds / 3 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"working\n", cx);
            });
            cx.executor().advance_clock(Duration::from_secs(3));
            cx.run_until_parked();
        }
    }

    /// Simulates the silent gap that ends a busy period.
    fn finish_terminal_task(cx: &mut TestAppContext) {
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
    }

    fn terminal_notification_count(cx: &TestAppContext) -> usize {
        cx.windows()
            .iter()
            .filter(|window| {
                window
                    .downcast::<notifications::PopupNotification>()
                    .is_some()
            })
            .count()
    }

    #[gpui::test]
    async fn terminal_long_task_notification_follows_unfocused_completion(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        // The user is looking at something else while the task runs.
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, &mut cx);

        run_terminal_for(&terminal, 66, &mut cx);
        assert_eq!(
            terminal_notification_count(&cx),
            0,
            "a terminal that is still producing output must not notify"
        );

        finish_terminal_task(&mut cx);
        assert_eq!(
            terminal_notification_count(&cx),
            1,
            "a long terminal task must notify when it stops producing output"
        );
    }

    #[gpui::test]
    async fn terminal_short_task_does_not_notify(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, &mut cx);

        run_terminal_for(&terminal, 30, &mut cx);
        finish_terminal_task(&mut cx);

        assert_eq!(
            terminal_notification_count(&cx),
            0,
            "a task shorter than a minute must not notify"
        );
    }

    #[gpui::test]
    async fn terminal_long_task_notification_is_skipped_while_focused(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, &mut cx);

        run_terminal_for(&terminal, 66, &mut cx);
        finish_terminal_task(&mut cx);

        assert_eq!(
            terminal_notification_count(&cx),
            0,
            "a focused terminal must not pop up a notification"
        );
    }

    #[gpui::test]
    async fn terminal_notification_is_dismissed_when_terminal_is_focused(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, &mut cx);

        run_terminal_for(&terminal, 66, &mut cx);
        finish_terminal_task(&mut cx);
        assert_eq!(terminal_notification_count(&cx), 1);

        // Bring another terminal to the front, then come back to this one.
        add_display_only_terminal(&project, window_handle, true, false, &mut cx);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        window_handle
            .update(&mut cx, |_, window, cx| {
                window.activate_window();
                workspace.update(cx, |workspace, cx| {
                    assert!(
                        workspace.activate_item(&terminal_view, true, true, window, cx),
                        "the terminal should still be open"
                    );
                });
            })
            .unwrap();
        cx.run_until_parked();
        // Focus listeners only run while a frame is being drawn.
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            terminal_notification_count(&cx),
            0,
            "returning to the terminal must dismiss its notification"
        );
    }

    #[gpui::test]
    async fn terminal_notification_respects_the_setting(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .terminal
                        .get_or_insert_default()
                        .notify_on_long_task_finish = Some(false);
                });
            });
        });
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, &mut cx);

        run_terminal_for(&terminal, 66, &mut cx);
        finish_terminal_task(&mut cx);

        assert_eq!(
            terminal_notification_count(&cx),
            0,
            "the setting must be able to disable long-task notifications"
        );
    }

    #[gpui::test]
    async fn terminal_notifications_stack_up_to_three(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();

        for finished in 1..=4 {
            let (_pane, terminal, _terminal_view) =
                add_display_only_terminal(&project, window_handle, false, false, &mut cx);
            run_terminal_for(&terminal, 66, &mut cx);
            finish_terminal_task(&mut cx);

            assert_eq!(
                terminal_notification_count(&cx),
                finished.min(3),
                "notifications must stack, closing the oldest beyond three"
            );
        }
    }

    fn visible_terminal_notifications(
        cx: &TestAppContext,
    ) -> Vec<(gpui::EntityId, Entity<notifications::PopupNotification>)> {
        cx.update(|cx| {
            TerminalNotificationStack::global(cx)
                .read(cx)
                .visible_notifications()
        })
    }

    /// Y offsets of the popup windows, ordered from the top of the screen down.
    fn terminal_notification_offsets(cx: &mut VisualTestContext) -> Vec<Pixels> {
        let mut offsets = Vec::new();
        for window in cx.windows() {
            let Some(handle) = window.downcast::<notifications::PopupNotification>() else {
                continue;
            };
            let Ok(offset) = handle.update(cx, |_, window, _| window.bounds().origin.y) else {
                continue;
            };
            offsets.push(offset);
        }
        offsets.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        offsets
    }

    #[gpui::test]
    async fn terminal_notifications_reflow_when_one_is_dismissed(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();

        for _ in 0..3 {
            let (_pane, terminal, _terminal_view) =
                add_display_only_terminal(&project, window_handle, false, false, &mut cx);
            run_terminal_for(&terminal, 66, &mut cx);
            finish_terminal_task(&mut cx);
        }

        let offsets = terminal_notification_offsets(&mut cx);
        assert_eq!(offsets.len(), 3, "three notifications must be visible");
        let slot_height =
            notifications::POPUP_NOTIFICATION_HEIGHT + notifications::POPUP_NOTIFICATION_GAP;
        assert_eq!(offsets[1] - offsets[0], slot_height);
        assert_eq!(offsets[2] - offsets[1], slot_height);

        // Dismiss the middle popup the way a click on its button would.
        let mut popups = Vec::new();
        for window in cx.windows() {
            let Some(handle) = window.downcast::<notifications::PopupNotification>() else {
                continue;
            };
            let Ok(offset) = handle.update(&mut cx, |_, window, _| window.bounds().origin.y) else {
                continue;
            };
            popups.push((offset, handle));
        }
        popups.sort_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let (_, middle) = popups.swap_remove(1);
        middle
            .update(&mut cx, |popup, _, cx| popup.dismiss(cx))
            .expect("the middle popup window must still be open");
        cx.run_until_parked();

        let offsets = terminal_notification_offsets(&mut cx);
        assert_eq!(offsets.len(), 2, "the dismissed popup must close");
        assert_eq!(
            offsets[1] - offsets[0],
            slot_height,
            "the remaining popups must move up instead of leaving a hole"
        );
    }

    #[gpui::test]
    async fn terminal_notifications_stack_newest_first(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.deactivate_window();

        let mut views = Vec::new();
        for _ in 0..3 {
            let (_pane, terminal, terminal_view) =
                add_display_only_terminal(&project, window_handle, false, false, &mut cx);
            run_terminal_for(&terminal, 66, &mut cx);
            finish_terminal_task(&mut cx);
            views.push(terminal_view.entity_id());
        }

        let ids = |cx: &TestAppContext| {
            visible_terminal_notifications(cx)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(&cx),
            vec![views[2], views[1], views[0]],
            "the newest notification must occupy the top slot"
        );

        // A fourth notification evicts the oldest and takes the top slot.
        let (_pane, fourth, four_view) =
            add_display_only_terminal(&project, window_handle, false, false, &mut cx);
        run_terminal_for(&fourth, 66, &mut cx);
        finish_terminal_task(&mut cx);

        assert_eq!(
            ids(&cx),
            vec![four_view.entity_id(), views[2], views[1]],
            "a full stack must evict the oldest and keep the newest on top"
        );

        // Dismissing the middle notification pulls the bottom one up.
        let middle = visible_terminal_notifications(&cx)
            .into_iter()
            .nth(1)
            .map(|(_, popup)| popup)
            .expect("the middle notification must be visible");
        middle.update(&mut cx, |popup, cx| popup.dismiss(cx));
        cx.run_until_parked();

        assert_eq!(
            ids(&cx),
            vec![four_view.entity_id(), views[1]],
            "dismissing a notification must close the gap it leaves behind"
        );
        assert_eq!(terminal_notification_count(&cx), 2);
    }

    #[gpui::test]
    async fn replacing_output_resets_view_scrolling_hover_and_search(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_raw_output(b"\x1b[1 q", cx);
        });
        cx.run_until_parked();
        assert!(terminal_view.read_with(&cx, |view, _| view.blinking_terminal_enabled));
        cx.update(|_, cx| {
            terminal_view.update(cx, |view, _| {
                view.scroll_top = px(25.);
                view.scroll_handle.future_display_offset.set(Some(3));
                view.hover = Some(HoverTarget {
                    tooltip: "stale".into(),
                    hovered_word: HoveredWord {
                        word: "stale".into(),
                        word_match: Range::new(
                            terminal::Point::new(0, 0),
                            terminal::Point::new(0, 5),
                        ),
                        id: 0,
                    },
                });
            });
            terminal.update(cx, |terminal, cx| {
                terminal.write_raw_output(b"old", cx);
                terminal.matches.push(Range::new(
                    terminal::Point::new(0, 0),
                    terminal::Point::new(0, 3),
                ));
                terminal
                    .replace_display_output(b"new", cx)
                    .expect("replace");
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let view = terminal_view.read(cx);
            assert_eq!(view.scroll_top, Pixels::ZERO);
            assert!(view.scroll_handle.future_display_offset.get().is_none());
            assert!(view.hover.is_none());
            assert!(view.is_read_only());
            assert!(!view.blinking_terminal_enabled);
            assert!(terminal.read(cx).matches.is_empty());
        });
    }

    #[gpui::test]
    async fn edit_menu_copy_and_paste_are_available_when_terminal_is_focused(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.is_action_available(&editor::actions::Copy, cx));
            assert!(window.is_action_available(&editor::actions::Paste, cx));

            cx.write_to_clipboard(gpui::ClipboardItem::new_string("foo".to_string()));
            terminal.update(cx, |terminal, _| terminal.take_input_log());
            window.dispatch_action(Box::new(editor::actions::Paste), cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
            assert_eq!(input_log, vec![b"foo".to_vec()]);
        });
    }

    #[gpui::test]
    async fn read_only_blocks_input_actions_and_preserves_output(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let rerun_count = Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            cx.on_action({
                let rerun_count = rerun_count.clone();
                move |_: &zed_actions::Rerun, _| rerun_count.set(rerun_count.get() + 1)
            });
        });
        let (pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        for output in [
            b"provider output".as_slice(),
            b"\x1b[?1049hprovider alternate-screen output".as_slice(),
        ] {
            let content = cx.update(|window, cx| {
                terminal.update(cx, |terminal, cx| {
                    terminal.write_output(output, cx);
                    terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                    terminal.get_content()
                })
            });
            cx.simulate_keystrokes("a enter ctrl-v shift-up");
            cx.update(|_, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string("clipboard input".into()));
            });

            let actions: Vec<Box<dyn Action>> = vec![
                Box::new(SendText("direct input".into())),
                Box::new(SendKeystroke("enter".into())),
                Box::new(Paste),
                Box::new(editor::actions::Paste),
                Box::new(PasteText),
                Box::new(Clear),
                Box::new(ShowCharacterPalette),
                Box::new(RerunTask),
            ];
            for action in actions {
                cx.update(|window, cx| window.dispatch_action(action, cx));
                cx.run_until_parked();
            }
            cx.update(|window, cx| {
                let paths = ExternalPaths(vec![PathBuf::from(util::path!("/root.txt"))].into());
                assert!(!pane.update(cx, |pane, cx| {
                    terminal_view.update(cx, |view, cx| view.handle_drop(pane, &paths, window, cx))
                }));
                terminal_view.update(cx, |view, cx| {
                    view.add_paths_to_terminal(paths.paths(), window, cx);
                });
                terminal.update(cx, |terminal, cx| {
                    terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                    assert!(terminal.take_input_log().is_empty());
                    assert!(terminal.take_pty_write_log().is_empty());
                    assert_eq!(terminal.get_content(), content);
                });
            });
        }
        assert_eq!(rerun_count.get(), 0);
    }

    #[gpui::test]
    async fn read_only_preserves_vi_navigation_without_enabling_input(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"first line\nsecond line\n", cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
            window.dispatch_action(Box::new(ToggleViMode), cx);
        });
        cx.run_until_parked();
        let cursor = terminal.read_with(&cx, |terminal, _| {
            assert!(terminal.vi_mode_enabled());
            terminal.last_content.cursor.point
        });
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(SendKeystroke("k".into())), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            terminal.read_with(&cx, |terminal, _| terminal.last_content.cursor.point.line),
            cursor.line - 1,
        );
        cx.simulate_keystrokes("v l");
        assert!(
            terminal
                .read_with(&cx, |terminal, _| terminal
                    .last_content
                    .selection_text
                    .clone())
                .is_some_and(|text| !text.is_empty()),
        );
        cx.simulate_keystrokes("y");
        assert!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .is_some_and(|text| !text.is_empty()),
        );
        cx.simulate_keystrokes("i");
        assert!(!terminal.read_with(&cx, |terminal, _| terminal.vi_mode_enabled()));
        cx.simulate_keystrokes("a enter");
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(SendKeystroke("enter".into())), cx);
        });
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty()
        );
    }

    #[gpui::test]
    async fn read_only_mouse_selection_and_focus_do_not_report_input(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, true, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"\x1b[?1003h\x1b[?1006h\x1b[?1004hhello world\n", cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
                terminal.take_pty_write_log();
            });
            window.blur(cx);
        });
        cx.run_until_parked();
        let bounds = terminal.read_with(&cx, |terminal, _| terminal.last_content.terminal_bounds);
        let start =
            bounds.bounds.origin + gpui::point(bounds.cell_width * 0.1, bounds.line_height * 0.5);
        let end =
            bounds.bounds.origin + gpui::point(bounds.cell_width * 5.1, bounds.line_height * 0.5);
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), gpui::Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::default());
        cx.update(|window, cx| window.dispatch_action(Box::new(Copy), cx));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("hello".into()),
        );
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_pty_write_log())
                .is_empty()
        );
    }

    #[gpui::test]
    async fn shift_up_scrolls_history_in_normal_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let output = (0..200)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(output.as_bytes(), cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(!terminal.last_content.mode.contains(Modes::ALT_SCREEN));
            assert_eq!(terminal.last_content.display_offset, 0);
        });

        cx.simulate_keystrokes("shift-up");
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx)
            });
        });

        assert_eq!(
            terminal.read_with(&cx, |terminal, _| terminal.last_content.display_offset),
            1,
            "shift-up should scroll terminal history in the normal screen",
        );
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "shift-up in the normal screen should not be forwarded to the shell",
        );
    }

    #[gpui::test]
    async fn shift_up_is_forwarded_to_program_in_alt_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(ENTER_ALT_SCREEN, cx);
                terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(terminal.last_content.mode.contains(Modes::ALT_SCREEN));
        });

        cx.simulate_keystrokes("shift-up");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![SHIFT_UP_ESCAPE.to_vec()],
            "shift-up should be forwarded to the program in the alternate screen",
        );
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn ctrl_q_is_forwarded_to_terminal_not_quit(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("ctrl-q");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![vec![0x11]],
            "ctrl-q in a focused terminal should send 0x11 to the PTY, not trigger zed::Quit",
        );
    }

    #[gpui::test]
    async fn altgr_character_input_is_not_swallowed_as_meta_sequence(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.terminal.get_or_insert_default().option_as_meta = Some(true);
                });
            });
        });
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, false, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let mut altgr_a = Keystroke::parse("ctrl-alt-a").unwrap();
        altgr_a.key_char = Some("ą".to_string());

        let propagate = cx.update(|window, cx| {
            window
                .dispatch_event(
                    gpui::PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: altgr_a.clone(),
                        is_held: false,
                        prefer_character_input: true,
                    }),
                    cx,
                )
                .propagate
        });
        assert!(
            propagate,
            "a keystroke that produced a character must propagate so the platform can commit the text",
        );
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            Vec::<Vec<u8>>::new(),
            "AltGr-produced characters must not be sent as meta escape sequences",
        );

        let propagate = cx.update(|window, cx| {
            window
                .dispatch_event(
                    gpui::PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: altgr_a,
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                )
                .propagate
        });
        assert!(!propagate);
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![b"\x1b\x01".to_vec()],
            "ctrl-alt-a without character input preference is still sent as meta ctrl-a",
        );
    }

    // Working directory calculation tests

    // No Worktrees in project -> home_dir()
    #[gpui::test]
    async fn no_worktree(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_none());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, dirs::home_dir());
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, None);
        });
    }

    #[gpui::test]
    async fn remote_no_worktree_uses_remote_shell_default_cwd(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (_project, workspace) = init_remote_test(cx, server_cx).await;

        cx.read(|cx| {
            let workspace = workspace.read(cx);

            assert!(workspace.project().read(cx).is_remote());
            assert!(workspace.worktrees(cx).next().is_none());
            assert_eq!(default_working_directory(workspace, cx), None);
        });
    }

    // No active entry, but a worktree, worktree is a file -> parent directory
    #[gpui::test]
    async fn no_active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        create_file_wt(project.clone(), "/root.txt", cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
        });
    }

    // No active entry, but a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn no_active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    // Active entry with a work tree, worktree is a file -> worktree_folder()
    #[gpui::test]
    async fn active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_file_wt(project.clone(), "/root2.txt", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // Active entry, with a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_folder_wt(project.clone(), "/root2/", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root2/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // active_entry_directory: No active entry -> returns None (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_no_active_entry(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;

        cx.update(|cx| {
            assert!(project.read(cx).active_entry().is_none());

            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, None);
        });
    }

    // active_entry_directory: Active entry is file -> returns parent directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_file(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        let entry = create_file_in_worktree(wt.clone(), "src/main.rs", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/src").to_path_buf()));
        });
    }

    // active_entry_directory: Active entry is directory -> returns that directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_dir(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    /// Creates a worktree with 1 file: /root.txt
    pub async fn init_test(cx: &mut TestAppContext) -> (Entity<Project>, Entity<Workspace>) {
        let (project, workspace, _) = init_test_with_window(cx).await;
        (project, workspace)
    }

    fn load_default_keymap(cx: &mut App) {
        cx.bind_keys(
            settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .unwrap(),
        );
    }

    pub(super) fn add_display_only_terminal(
        project: &Entity<Project>,
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        focus: bool,
        read_only: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Pane>, Entity<Terminal>, Entity<TerminalView>) {
        let project = project.clone();
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let active_pane = workspace.read(cx).active_pane().clone();

                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        PathStyle::local(),
                    )
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.downgrade(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                    .with_read_only(read_only)
                });

                active_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                if focus {
                    let focus_handle = terminal_view.read(cx).focus_handle.clone();
                    focus_handle.focus(window, cx);
                }

                (active_pane, terminal, terminal_view)
            })
            .unwrap()
    }

    #[gpui::test]
    async fn moving_terminal_to_new_window_preserves_view_and_terminal(cx: &mut TestAppContext) {
        let (project, source_workspace, source_window) = init_test_with_window(cx).await;
        let (source_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, source_window, false, false, cx);
        let original_item_id = terminal_view.entity_id();
        let original_terminal_id = terminal.entity_id();

        let moved = source_window
            .update(cx, |_, window, cx| {
                TerminalView::detach_to_new_window(
                    terminal_view.clone(),
                    source_pane.clone(),
                    window,
                    cx,
                )
            })
            .unwrap();
        assert!(moved);
        assert!(source_workspace.read_with(cx, |workspace, cx| {
            workspace.pane_for_entity_id(original_item_id).is_none()
                && workspace.project() == &project
                && workspace.active_item(cx).is_none()
        }));

        let destination_workspace = cx
            .windows()
            .into_iter()
            .filter(|window| window.window_id() != source_window.window_id())
            .find_map(|window| {
                window
                    .downcast::<MultiWorkspace>()?
                    .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                    .ok()
            })
            .expect("a destination workspace should be opened");
        assert!(destination_workspace.read_with(cx, |workspace, cx| {
            workspace.is_auxiliary()
                && workspace.project() == &project
                && workspace.active_item(cx).is_some_and(|item| {
                    item.item_id() == original_item_id
                        && item.downcast::<TerminalView>().is_some_and(|view| {
                            view.read(cx).terminal.entity_id() == original_terminal_id
                        })
                })
        }));
        assert_eq!(
            terminal_view.read_with(cx, |terminal_view, _| {
                terminal_view.workspace.entity_id()
            }),
            destination_workspace.entity_id()
        );
    }

    #[gpui::test]
    async fn moving_terminal_to_existing_window_preserves_view_and_terminal(
        cx: &mut TestAppContext,
    ) {
        let (project, source_workspace, source_window) = init_test_with_window(cx).await;
        let (source_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, source_window, false, false, cx);
        let original_item_id = terminal_view.entity_id();
        let original_terminal_id = terminal.entity_id();
        let app_state =
            source_workspace.read_with(cx, |workspace, _| workspace.app_state().clone());
        let project_for_window = project.clone();
        let destination_window = cx
            .update(|cx| {
                cx.open_window(gpui::WindowOptions::default(), |window, cx| {
                    let workspace = cx.new(|cx| {
                        Workspace::new_auxiliary(
                            project_for_window.clone(),
                            app_state.clone(),
                            window,
                            cx,
                        )
                    });
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                })
            })
            .unwrap();

        let moved = source_window
            .update(cx, |_, window, cx| {
                TerminalView::detach_to_window(
                    terminal_view.clone(),
                    destination_window.into(),
                    source_pane.clone(),
                    window,
                    cx,
                )
            })
            .unwrap();
        assert!(moved);
        assert!(source_workspace.read_with(cx, |workspace, cx| {
            workspace.pane_for_entity_id(original_item_id).is_none()
                && workspace.active_item(cx).is_none()
        }));

        destination_window
            .update(cx, |multi_workspace, _, cx| {
                let destination_workspace = multi_workspace.workspace().clone();
                assert!(destination_workspace.read_with(cx, |workspace, cx| {
                    workspace.is_auxiliary()
                        && workspace.project() == &project
                        && workspace.active_item(cx).is_some_and(|item| {
                            item.item_id() == original_item_id
                                && item.downcast::<TerminalView>().is_some_and(|view| {
                                    view.read(cx).terminal.entity_id() == original_terminal_id
                                })
                        })
                }));
                assert_eq!(
                    terminal_view.read_with(cx, |terminal_view, _| {
                        terminal_view.workspace.entity_id()
                    }),
                    destination_workspace.entity_id()
                );
            })
            .unwrap();
    }

    /// Creates a worktree with 1 file /root.txt and returns the project, workspace, and window handle.
    pub(super) async fn init_test_with_window(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        let params = cx.update(AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let project = Project::test(params.fs.clone(), [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace, window_handle)
    }

    async fn init_remote_test(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (Entity<Project>, Entity<Workspace>) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let params = cx.update(AppState::test);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        server_session.add_request_handler::<rpc::proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_entity, _envelope, _cx| async { Ok(rpc::proto::Ack {}) },
        );
        drop(connect_guard);

        let remote_client = RemoteClient::connect_mock(opts, cx).await;
        let project = cx.update(|cx| {
            Project::remote(
                remote_client,
                params.client.clone(),
                params.node_runtime.clone(),
                params.user_store.clone(),
                params.languages.clone(),
                params.fs.clone(),
                false,
                cx,
            )
        });

        let window_handle = cx.add_window({
            let params = params.clone();
            let project_for_workspace = project.clone();
            move |window, cx| {
                window.activate_window();
                let workspace = cx.new(|cx| {
                    Workspace::new(
                        None,
                        project_for_workspace.clone(),
                        params.clone(),
                        window,
                        cx,
                    )
                });
                MultiWorkspace::new(workspace, window, cx)
            }
        });
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace)
    }

    /// Creates a file in the given worktree and returns its entry.
    async fn create_file_in_worktree(
        worktree: Entity<Worktree>,
        relative_path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> Entry {
        cx.update(|cx| {
            worktree.update(cx, |worktree, cx| {
                worktree.create_entry(
                    RelPath::new(relative_path.as_ref(), PathStyle::local())
                        .unwrap()
                        .as_ref()
                        .into(),
                    false,
                    None,
                    cx,
                )
            })
        })
        .await
        .unwrap()
        .into_included()
        .unwrap()
    }

    /// Creates a worktree with 1 folder: /root{suffix}/
    async fn create_folder_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, true, path, cx).await
    }

    /// Creates a worktree with 1 file: /root{suffix}.txt
    async fn create_file_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, false, path, cx).await
    }

    async fn create_wt(
        project: Entity<Project>,
        is_dir: bool,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        let (wt, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            })
            .await
            .unwrap();

        let entry = cx
            .update(|cx| {
                wt.update(cx, |wt, cx| {
                    wt.create_entry(RelPath::empty_arc(), is_dir, None, cx)
                })
            })
            .await
            .unwrap()
            .into_included()
            .unwrap();

        (wt, entry)
    }

    pub fn insert_active_entry_for(
        wt: Entity<Worktree>,
        entry: Entry,
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let p = ProjectPath {
                worktree_id: wt.read(cx).id(),
                path: entry.path,
            };
            project.update(cx, |project, cx| project.set_active_path(Some(p), cx));
        });
    }

    // Terminal drag/drop test

    #[gpui::test]
    async fn test_handle_drop_writes_paths_for_all_drop_types(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;

        let (worktree, _) = create_folder_wt(project.clone(), "/root/", cx).await;
        let first_entry = create_file_in_worktree(worktree.clone(), "first.txt", cx).await;
        let second_entry = create_file_in_worktree(worktree.clone(), "second.txt", cx).await;

        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let first_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: first_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();
        let second_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();

        let (active_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);

        let tab_item = window_handle
            .update(cx, |_, window, cx| {
                let tab_project_item = cx.new(|_| TestProjectItem {
                    entry_id: Some(second_entry.id),
                    project_path: Some(ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    }),
                    is_dirty: false,
                });
                let tab_item =
                    cx.new(|cx| TestItem::new(cx).with_project_items(&[tab_project_item]));
                active_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(tab_item.clone()), true, false, None, window, cx);
                });
                tab_item
            })
            .unwrap();

        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let terminal_view_index =
                    active_pane.read(cx).index_for_item(&terminal_view).unwrap();
                let dragged_tab_index = active_pane.read(cx).index_for_item(&tab_item).unwrap();

                assert!(
                    workspace.read(cx).pane_for(&terminal_view).is_some(),
                    "terminal view not registered with workspace after run_until_parked"
                );

                // Dragging an external file should write its path to the terminal
                let external_paths = ExternalPaths(vec![first_path.clone()].into());
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &external_paths,
                    &expected_drop_text(std::slice::from_ref(&first_path)),
                    window,
                    cx,
                );

                // Dragging a tab should write the path of the tab's item to the terminal
                let dragged_tab = DraggedTab {
                    pane: active_pane.clone(),
                    item: Box::new(tab_item.clone()),
                    ix: dragged_tab_index,
                    detail: 0,
                    is_active: false,
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_tab,
                    &expected_drop_text(std::slice::from_ref(&second_path)),
                    window,
                    cx,
                );

                // Dragging multiple selections should write both paths to the terminal
                let dragged_selection = DraggedSelection {
                    active_selection: SelectedEntry {
                        worktree_id,
                        entry_id: first_entry.id,
                    },
                    marked_selections: Arc::from([
                        SelectedEntry {
                            worktree_id,
                            entry_id: first_entry.id,
                        },
                        SelectedEntry {
                            worktree_id,
                            entry_id: second_entry.id,
                        },
                    ]),
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_selection,
                    &expected_drop_text(&[first_path.clone(), second_path.clone()]),
                    window,
                    cx,
                );

                // Dropping a project entry should write the entry's path to the terminal
                let dropped_entry_id = first_entry.id;
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dropped_entry_id,
                    &expected_drop_text(&[first_path]),
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    // Terminal rename tests

    #[gpui::test]
    async fn test_custom_title_initially_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, _cx| {
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_set_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("frontend".to_string()), cx);
            assert_eq!(view.custom_title(), Some("frontend"));
        });
    }

    #[gpui::test]
    async fn test_set_custom_title_empty_becomes_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("test".to_string()), cx);
            assert_eq!(view.custom_title(), Some("test"));

            view.set_custom_title(Some("".to_string()), cx);
            assert!(view.custom_title().is_none());

            view.set_custom_title(Some("  ".to_string()), cx);
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_custom_title_marks_needs_serialize(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.needs_serialize = false;
            view.set_custom_title(Some("new_label".to_string()), cx);
            assert!(view.needs_serialize);
        });
    }

    #[gpui::test]
    async fn test_tab_content_uses_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("my-server".to_string()), cx);
            let text = view.tab_content_text(0, cx);
            assert_eq!(text.as_ref(), "my-server");
        });

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(None, cx);
            let text = view.tab_content_text(0, cx);
            assert_ne!(text.as_ref(), "my-server");
        });
    }

    #[gpui::test]
    async fn test_tab_content_follows_program_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        let tab_updates = Rc::new(Cell::new(0_usize));
        cx.update(|cx| {
            cx.subscribe(&terminal_view, {
                let tab_updates = tab_updates.clone();
                move |_, event: &ItemEvent, _| {
                    if *event == ItemEvent::UpdateTab {
                        tab_updates.set(tab_updates.get() + 1);
                    }
                }
            })
        })
        .detach();

        let updates_before_title = tab_updates.get();
        terminal.update(cx, |terminal, cx| {
            terminal.breadcrumb_text = "pi - zed".to_string();
            cx.emit(terminal::Event::BreadcrumbsChanged);
        });

        terminal_view.update(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx).as_ref(), "pi - zed");
            assert_eq!(view.tab_content_text(1, cx).as_ref(), "pi - zed");
        });
        assert!(
            tab_updates.get() > updates_before_title,
            "a program title change must refresh the terminal tab"
        );

        terminal.update(cx, |terminal, cx| {
            terminal.breadcrumb_text = "cargo build".to_string();
            cx.emit(terminal::Event::BreadcrumbsChanged);
        });
        terminal_view.update(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx).as_ref(), "cargo build");
        });
    }

    #[gpui::test]
    async fn test_custom_title_overrides_program_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal.update(cx, |terminal, _| {
            terminal.breadcrumb_text = "pi - zed".to_string();
        });
        terminal_view.update(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx).as_ref(), "pi - zed");
            view.set_custom_title(Some("my-server".to_string()), cx);
            assert_eq!(view.tab_content_text(0, cx).as_ref(), "my-server");
        });

        terminal.update(cx, |terminal, _| {
            terminal.breadcrumb_text = "somewhere else".to_string();
        });
        terminal_view.update(cx, |view, cx| {
            assert_eq!(
                view.tab_content_text(0, cx).as_ref(),
                "my-server",
                "a manual rename must not follow the program title"
            );
            view.set_custom_title(None, cx);
            assert_eq!(view.tab_content_text(0, cx).as_ref(), "somewhere else");
        });
    }

    #[gpui::test]
    async fn test_tab_content_falls_back_without_program_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal.update(cx, |terminal, _| terminal.breadcrumb_text.clear());
        terminal_view.update(cx, |view, cx| {
            let fallback = view.terminal().read(cx).title(true);
            assert!(!fallback.is_empty());
            assert_eq!(
                view.tab_content_text(0, cx).as_ref(),
                fallback,
                "without a program title the tab keeps the shell/process label"
            );
        });
    }

    async fn draw_standalone_terminal(
        output: &[u8],
        cx: &mut TestAppContext,
    ) -> (gpui::Bounds<Pixels>, gpui::Size<Pixels>) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(output, cx);
        });

        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });

        let draw_size = gpui::size(px(400.), px(201.));
        cx.simulate_resize(draw_size);
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });
        cx.run_until_parked();
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });

        let bounds = terminal.read_with(cx, |terminal, _| {
            terminal.last_content().terminal_bounds.bounds
        });
        (bounds, draw_size)
    }

    #[gpui::test]
    async fn test_short_standalone_terminal_stays_top_anchored_on_resize(cx: &mut TestAppContext) {
        let (bounds, _) = draw_standalone_terminal(b"$ ", cx).await;
        assert_eq!(bounds.origin.y, px(0.));
    }

    #[gpui::test]
    async fn test_full_standalone_terminal_stays_bottom_anchored_on_resize(
        cx: &mut TestAppContext,
    ) {
        let (bounds, draw_size) = draw_standalone_terminal(
            b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n",
            cx,
        )
        .await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_short_alt_screen_stays_bottom_anchored_on_resize(cx: &mut TestAppContext) {
        let (bounds, draw_size) = draw_standalone_terminal(b"\x1b[?1049h$ ", cx).await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_inline_terminal_displays_all_of_its_lines(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            let mut terminal_view = TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            );
            terminal_view.set_embedded_mode(None, cx);
            terminal_view
        });

        for _ in 1..=20 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"line\n", cx);
            });
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
            terminal.read_with(cx, |terminal, _| {
                assert_eq!(terminal.viewport_lines(), terminal.total_lines());
            })
        }
    }

    #[gpui::test]
    async fn test_inline_terminal_shrinks_after_clear(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            let mut terminal_view = TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            );
            terminal_view.set_embedded_mode(None, cx);
            terminal_view
        });

        for _ in 1..=20 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"line\n", cx);
            });
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
        }
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.total_lines(), 21);
        });

        terminal.update(cx, |terminal, _| terminal.clear());
        for _ in 1..=2 {
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
        }
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.total_lines(), 1);
            assert_eq!(terminal.viewport_lines(), 1);
        });
    }

    #[gpui::test]
    async fn test_tab_content_shows_terminal_title_when_custom_title_directly_set_empty(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty(),
                "Tab should show terminal title, not empty string; got: '{}'",
                text
            );
        });

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("   ".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty() && text.as_ref() != "   ",
                "Tab should show terminal title, not whitespace; got: '{}'",
                text
            );
        });
    }

    #[test]
    fn hosting_a_terminal_replaces_promotion_with_the_hosted_actions() {
        let unhosted = hosted_terminal_actions(true, false, true);
        assert!(unhosted.can_host);
        assert!(!unhosted.can_manage);

        let controller = hosted_terminal_actions(true, true, true);
        assert!(!controller.can_host, "promotion must disappear once hosted");
        assert!(controller.can_manage);

        let viewer = hosted_terminal_actions(true, true, false);
        assert!(!viewer.can_host);
        assert!(viewer.can_manage);

        let local = hosted_terminal_actions(false, false, true);
        assert!(!local.can_host);
        assert!(!local.can_manage);
    }
}
