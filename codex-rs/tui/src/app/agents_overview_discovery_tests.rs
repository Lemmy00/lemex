//! Demand-driven discovery, cursor retry, and visible Show more behavior.

#![cfg(test)]

use super::*;
use crate::app::agents_overview_discovery::AgentsOverviewDiscovery;
use crate::app::agents_overview_discovery::list_pinned_threads;
use crate::app::backend_sessions::BackendSessions;
use crate::app::resume_preparation::BackendSettings;
use crate::app::tests::test_thread_session;
use crate::app::tests::test_turn;
use crate::app::thread_events::ThreadEventStore;
use crate::app::view_navigation::Direction;
use crate::app_event::AgentsOverviewAction;
use crate::app_server_session::AppServerSessionEvent;
use crate::app_server_session::ThreadParamsMode;
use crate::chatwidget::tests::helpers::normalize_agent_center_snapshot;
use codex_app_server_client::ChannelCommand;
use codex_app_server_client::ChannelOperation;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemsListCursor;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadStatus::Idle;
use codex_app_server_protocol::ThreadUnarchivedNotification;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn rapid_search_edits_share_a_blocked_first_page() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let owner = BackendId::new();
    let (mut cloud, mut commands, _server_events) =
        overview_session_stub(owner, ThreadParamsMode::Cloud);
    app.bind_test_backend(owner);
    app.backend_registry.connect(&cloud);
    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("a".into());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();

    let event = events.recv().await.expect("initial search");
    assert!(matches!(event, AppEvent::SearchAgentsOverview(..)));
    app.handle_event(&mut tui, &mut cloud, event).await?;
    let page = tokio::time::timeout(
        Duration::from_secs(10),
        next_cloud_page(&mut commands, /*cursor*/ None),
    )
    .await?;
    // Each edit must bind to the same in-flight first page.
    for character in ['l', 'p', 'h', 'a'] {
        view.handle_key_event(KeyCode::Char(character).into());
        let event = events.recv().await.expect("edited search");
        assert!(matches!(event, AppEvent::SearchAgentsOverview(..)));
        app.handle_event(&mut tui, &mut cloud, event).await?;
    }
    let rows = ["Amber", "Alpine", "Alpha", "Alpha notes"].map(|title| {
        let mut row = overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            title,
            ThreadStatus::NotLoaded,
        );
        row.originator = Some("codex_cloud".into());
        row
    });
    page.response
        .send(Ok(Ok(json!({"data": rows, "nextCursor": null}))))
        .expect("the original request remains active");
    tokio::time::timeout(
        Duration::from_secs(10),
        finish_history_search(&mut app, &mut tui, &mut cloud, &mut events),
    )
    .await??;
    assert!(
        commands.try_recv().is_err(),
        "search issued a duplicate page"
    );

    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    let screen = super::command_center::screen(&view, /*width*/ 80, /*height*/ 16);
    let mut titles: Vec<_> = screen
        .lines()
        .filter_map(|line| line.split_once("○ ").map(|(_, title)| title))
        .map(|title| title.trim_start_matches(['☁', '\u{fe0f}', ' ']))
        .map(|title| title.split_once("  ").map_or(title, |(title, _)| title))
        .collect();
    titles.sort_unstable();
    insta::assert_snapshot!(titles.join("\n"), @"Alpha
Alpha notes");

    // An unattached Cloud rename only hints that inventory changed. The next
    // edit must fetch a new first page rather than reuse the old titles.
    app.handle_app_server_event(&cloud, AppServerEvent::CloudInventoryChanged(None))
        .await;
    view.handle_key_event(KeyCode::Char('b').into());
    let event = events.recv().await.expect("search after inventory change");
    app.handle_event(&mut tui, &mut cloud, event).await?;
    let page = tokio::time::timeout(
        Duration::from_secs(10),
        next_cloud_page(&mut commands, /*cursor*/ None),
    )
    .await?;
    let mut renamed = rows[2].clone();
    renamed.name = Some("Alphabeta".into());
    page.response
        .send(Ok(Ok(json!({"data": [renamed], "nextCursor": null}))))
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        finish_history_search(&mut app, &mut tui, &mut cloud, &mut events),
    )
    .await??;
    assert!(
        super::command_center::screen(
            &app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None),
            /*width*/ 80,
            /*height*/ 16,
        )
        .contains("Alphabeta")
    );
    Ok(())
}

#[tokio::test]
async fn deferred_subagent_backfill_replays_parked_request() -> Result<()> {
    let mut app = make_test_app().await;
    let root_id = ThreadId::new();
    attach_thread(&mut app, root_id);
    app.bind_task_root(root_id);
    app.bind_thread_view(Some(root_id));
    let child_id = ThreadId::new();
    let backend_id = app.selected_backend_id();
    let (mut cloud, mut commands, _events) =
        overview_session_stub(backend_id, ThreadParamsMode::Cloud);
    let child = overview_thread(child_id, Some(root_id), "Child task", ThreadStatus::Idle);
    let request = ServerRequest::ToolRequestUserInput {
        request_id: RequestId::Integer(42),
        params: ToolRequestUserInputParams {
            thread_id: child_id.to_string(),
            turn_id: "turn".into(),
            item_id: "question".into(),
            questions: Vec::new(),
            is_blocking: true,
            auto_resolution_ms: None,
        },
    };
    app.threads.overview.dispatched_requests.insert(
        child_id,
        vec![BufferedServerRequest::new(
            request.clone(),
            &cloud.request_handle(),
        )],
    );
    app.replay_agents_overview_requests(&cloud, root_id).await;
    assert!(
        app.threads
            .overview
            .dispatched_requests
            .contains_key(&child_id)
    );

    let serve_backfill = async {
        let list = commands.recv().await.expect("loaded thread list request");
        assert!(matches!(list.operation, ChannelOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadLoadedList { .. })));
        list.response
            .send(Ok(Ok(json!({"data": [child_id], "nextCursor": null}))))
            .unwrap();
        let read = commands.recv().await.expect("child thread read request");
        assert!(matches!(read.operation, ChannelOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadRead { params, .. }
                if params.thread_id == child.id && !params.include_turns)));
        read.response
            .send(Ok(Ok(json!({"thread": child, "readState": null}))))
            .unwrap();
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let backfill = crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut cloud,
        AppEvent::BackfillResumedSubagents {
            thread_id: root_id,
            backend_id
        },
    ));
    let (result, ()) = tokio::join!(backfill, serve_backfill);
    result?;
    assert!(
        app.threads
            .pending_app_server_requests
            .contains_server_request(&request)
    );
    Ok(())
}

#[tokio::test]
async fn overview_refresh_grows_visible_history_and_preserves_the_show_more_cursor() {
    let (client, mut commands, _events) = ChannelClient::channel(/*capacity*/ 1);
    let handle = AppServerClient::Channel(client).request_handle();
    let parent = None;
    let threads: Vec<_> = (0..66)
        .map(|rank| {
            let mut thread = overview_thread(ThreadId::new(), parent, "Task", ThreadStatus::Idle);
            thread.updated_at -= rank;
            (thread, false)
        })
        .collect();
    let (more, refill, refresh) = (Some(10), Some(2), None);
    let pages = [
        (more, None, Some((12..22, Some("h1")))),
        (more, Some("h1"), Some((22..32, Some("h2")))),
        (more, Some("h2"), Some((32..42, Some("h3")))),
        (more, Some("h3"), Some((42..52, Some("h4")))),
        (more, Some("h4"), Some((52..62, Some("h5")))),
        (refresh, None, Some((0..10, Some("r1")))),
        (refresh, Some("r1"), None),
        (refresh, None, Some((0..10, Some("r1")))),
        (refresh, Some("r1"), Some((10..20, Some("r2")))),
        (refill, Some("h5"), Some((62..64, Some("h6")))),
        (refresh, Some("r2"), Some((20..30, Some("r3")))),
        (refresh, Some("r3"), Some((30..40, Some("r4")))),
        (refresh, Some("r4"), Some((40..50, Some("r5")))),
        (refresh, Some("r5"), Some((50..60, Some("r6")))),
        (refresh, Some("r6"), Some((60..66, Some("r7")))),
        (more, Some("h6"), Some((64..66, None))),
    ];
    let mut discovery = AgentsOverviewDiscovery::default();
    let mut shown = HashSet::new();
    for (history_limit, cursor, page) in pages {
        let range = page.as_ref().map_or(0..0, |(range, _)| range.clone());
        let clipped_end = if cursor == Some("r6") { 64 } else { range.end };
        let expected = &threads[range.start..clipped_end];
        let complete = page.is_some();
        let response = page
            .map(|(range, next)| {
                let data: Vec<_> = threads[range].iter().map(|(thread, _)| thread).collect();
                json!({"data": data, "nextCursor": next})
            })
            .ok_or_else(|| JSONRPCErrorError {
                code: -32603,
                message: "Temporary list failure".into(),
                data: None,
            });
        let serve_page = async {
            next_cloud_page(&mut commands, cursor)
                .await
                .response
                .send(Ok(response))
                .unwrap();
        };
        let discover = discovery.next_overview_page(
            &handle,
            history_limit.unwrap_or(10),
            history_limit.is_none(),
        );
        let ((rows, ok), ()) = tokio::join!(discover, serve_page);
        assert_eq!((rows.as_slice(), ok), (expected, complete));
        shown.extend(rows.into_iter().map(|(thread, _)| thread.id));
        if cursor == Some("r1") && complete {
            assert_eq!(shown.len(), 62);
        }
        if !complete {
            assert!(discovery.has_cloud_refresh_pending());
        }
    }
    assert!(!discovery.has_cloud_refresh_pending());
    assert!(!discovery.has_more());
}

#[derive(Clone, Copy, PartialEq)]
enum CloudOpen {
    Active,
    Archived,
    ResumeUnknownAfterUnarchive,
}

async fn enter_overview_thread(
    app: &mut App,
    tui: &mut crate::tui::Tui,
    backends: &mut BackendSessions,
    events: &mut mpsc::UnboundedReceiver<AppEvent>,
    expected: ThreadId,
) -> Result<SessionTarget> {
    // This fixture injects keys directly and has no terminal input source.
    tui.pause_events();
    let index = app
        .agents_overview
        .visible_thread_ids
        .iter()
        .position(|id| *id == expected)
        .unwrap();
    for _ in 0..app.agents_overview.visible_thread_ids.len() {
        if app
            .chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID)
            == Some(index)
        {
            break;
        }
        app.chat_widget.handle_key_event(KeyCode::Down.into());
    }
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            if let AppEvent::SelectAgentsOverviewThread { thread_id } =
                events.recv().await.expect("overview selection event")
            {
                assert_eq!(thread_id, expected);
                break;
            }
        }
        let displayed = backends.registered_slot(app.selected_backend_id());
        app.select_agents_overview_thread(tui, backends.session_at_mut(displayed), expected)
            .await?;
        loop {
            if let AppEvent::ResumeBackendSession(target) =
                events.recv().await.expect("owner-routed resume event")
            {
                return Ok(target);
            }
        }
    })
    .await?
}

#[tokio::test]
async fn overview_parked_lifecycle_reseeds_and_ignores_the_canceled_page() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let parked_owner = BackendId::new();
    let displayed_owner = BackendId::new();
    let (mut parked, mut commands, _events) =
        overview_session_stub(parked_owner, ThreadParamsMode::Cloud);
    let [
        archived_id,
        displayed_id,
        replacement_id,
        tail_id,
        unarchived_id,
    ] = std::array::from_fn(|_| ThreadId::new());
    let [archived, displayed, replacement, tail, unarchived] = [
        (archived_id, "Parked archived task"),
        (displayed_id, "Displayed task"),
        (replacement_id, "Parked replacement"),
        (tail_id, "Older parked task"),
        (unarchived_id, "Newly unarchived task"),
    ]
    .map(|(id, name)| {
        overview_thread(
            id,
            /*parent_thread_id*/ None,
            name,
            ThreadStatus::NotLoaded,
        )
    });
    app.backend_registry.connect(&parked);
    app.backend_registry.observe(parked_owner, archived_id);
    app.backend_registry.observe(displayed_owner, displayed_id);
    app.bind_test_backend(parked_owner);
    app.agents_overview
        .initialized
        .extend([displayed_owner, parked_owner]);
    app.threads.overview.threads.extend([
        (archived_id, Some(archived.clone())),
        (displayed_id, Some(displayed.clone())),
    ]);
    let view = app.agents_overview_view(vec![archived.clone(), displayed], Some(displayed_id));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.agents_overview
        .refresh_recent_backends
        .insert(parked_owner);
    app.start_agents_overview_refresh_for_backend(parked_owner, parked.request_handle());
    let canceled_id = app.agents_overview.active_refresh.unwrap().0;
    let timeout = Duration::from_secs(/*secs*/ 10);
    let mut canceled = tokio::time::timeout(timeout, async {
        reject_cloud_pinned_list(&mut commands).await;
        next_cloud_page(&mut commands, /*cursor*/ None).await
    })
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let action = AgentsOverviewAction::Archive;
    app.run_agents_overview_action(&mut tui, &mut parked, archived_id, action)
        .await?;
    let archive = tokio::time::timeout(timeout, commands.recv())
        .await?
        .unwrap();
    app.bind_test_backend(displayed_owner);
    let parked_event = |notification| AppServerSessionEvent {
        backend_id: parked_owner,
        event: AppServerEvent::ServerNotification(Box::new(notification)),
    };

    app.handle_polled_backend_event(
        &parked,
        parked_event(ServerNotification::ThreadArchived(
            ThreadArchivedNotification {
                thread_id: archived_id.to_string(),
            },
        )),
    )
    .await;
    let overview = &app.agents_overview;
    let replacement_request = overview.active_refresh;
    assert_ne!(replacement_request.unwrap().0, canceled_id);
    assert!(!overview.visible_thread_ids.contains(&archived_id));
    tokio::time::timeout(timeout, canceled.response.closed()).await?;
    app.apply_agents_overview_thread_refresh(
        &parked,
        canceled_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            threads: HashMap::from([(
                archived_id,
                Some((archived.clone(), false, /*latest_prompt*/ None)),
            )]),
            last_messages: HashMap::new(),
            recent_seed_complete: true,
            discovery: None,
            pinned_thread_ids: None,
        }),
    );
    assert_eq!(app.agents_overview.active_refresh, replacement_request);
    assert!(!app.threads.overview.threads.contains_key(&archived_id));

    // The archive reply follows the notification, with no parked details or Show more queued.
    let mut refresh =
        tokio::time::timeout(timeout, next_cloud_overview_list(&mut commands)).await?;
    let (mut selected, _commands, _events) =
        overview_session_stub(displayed_owner, ThreadParamsMode::Embedded);
    archive.response.send(Ok(Ok(json!({})))).unwrap();
    tokio::time::timeout(timeout, app.drain_archives(&mut tui, &mut selected)).await??;
    tokio::time::timeout(timeout, refresh.response.closed()).await?;
    assert_eq!(
        app.agents_overview.active_refresh.map(|(_, owner)| owner),
        Some(parked_owner)
    );

    let serve = tokio::spawn(async move {
        let mut pages = [
            (None, replacement, Some("parked-tail")),
            (Some("parked-tail"), tail, None),
            (None, unarchived, None),
            (None, archived.clone(), None),
            (None, archived, None),
        ]
        .into_iter();
        while let Some(command) = commands.recv().await {
            let ChannelOperation::Request(request) = command.operation else {
                panic!("expected Cloud inventory request");
            };
            let response = match *request {
                ClientRequest::ThreadLoadedList { .. } => {
                    Ok(json!({"data": [], "nextCursor": null}))
                }
                ClientRequest::ThreadList { params, .. }
                    if params.sort_key == Some(ThreadSortKey::SectionPosition) =>
                {
                    Err(cloud_pinned_list_error())
                }
                ClientRequest::ThreadList { params, .. } => {
                    let (cursor, row, next) = pages.next().expect("planned parked page");
                    assert_eq!(params.cursor.as_deref(), cursor);
                    Ok(json!({"data": [row], "nextCursor": next}))
                }
                ClientRequest::ThreadRead { .. } => Err(JSONRPCErrorError {
                    code: -32603,
                    message: "Open the task to read it".into(),
                    data: None,
                }),
                other => panic!("unexpected parked request: {other:?}"),
            };
            command.response.send(Ok(response)).unwrap();
        }
        assert!(pages.next().is_none());
    });
    finish_overview_refresh(&mut app, &parked, &mut events).await;
    let overview = &app.agents_overview;
    assert!(overview.visible_thread_ids.contains(&replacement_id));
    assert!(overview.has_more(&app.backend_registry));
    app.show_more_agents_overview(&parked);
    finish_overview_refresh(&mut app, &parked, &mut events).await;
    assert!(app.agents_overview.visible_thread_ids.contains(&tail_id));
    assert!(!app.agents_overview.has_more(&app.backend_registry));

    assert_eq!(app.backend_registry.owner(unarchived_id), None);
    app.handle_polled_backend_event(
        &parked,
        parked_event(ServerNotification::ThreadUnarchived(
            ThreadUnarchivedNotification {
                thread_id: unarchived_id.to_string(),
            },
        )),
    )
    .await;
    finish_overview_refresh(&mut app, &parked, &mut events).await;
    let owner = app.backend_registry.owner(unarchived_id);
    assert_eq!(owner, Some(parked_owner));
    let rows = &app.agents_overview.visible_thread_ids;
    assert!(rows.contains(&unarchived_id));
    assert!(rows.contains(&displayed_id));
    assert_eq!(app.selected_backend_id(), displayed_owner);

    // The parked task was unarchived elsewhere, but its notification was missed.
    assert!(
        !app.agents_overview
            .visible_thread_ids
            .contains(&archived_id)
    );
    for event in [
        AppServerEvent::Lagged { skipped: 1 },
        AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
            codex_app_server_protocol::AccountUpdatedNotification {
                reason: None,
                auth_mode: None,
                plan_type: None,
            },
        ))),
    ] {
        app.handle_polled_backend_event(
            &parked,
            AppServerSessionEvent {
                backend_id: parked_owner,
                event,
            },
        )
        .await;
        assert_eq!(
            app.agents_overview.active_refresh.map(|(_, owner)| owner),
            Some(parked_owner)
        );
        finish_overview_refresh(&mut app, &parked, &mut events).await;
        assert!(
            app.agents_overview
                .visible_thread_ids
                .contains(&archived_id)
        );
        assert_eq!(app.selected_backend_id(), displayed_owner);
    }
    app.backend_registry.disconnect(parked_owner);
    app.handle_polled_backend_event(
        &parked,
        AppServerSessionEvent {
            backend_id: parked_owner,
            event: AppServerEvent::Lagged { skipped: 1 },
        },
    )
    .await;
    assert!(app.agents_overview.active_refresh.is_none());
    assert!(app.backend_registry.request_handle(parked_owner).is_none());
    drop(app);
    drop(parked);
    tokio::time::timeout(timeout, serve).await??;
    Ok(())
}

#[tokio::test]
async fn overview_show_more_refills_archived_rows_and_retries_without_losing_rows() -> Result<()> {
    check_discovery(/*mixed_sources*/ false).await?;
    check_discovery(/*mixed_sources*/ true).await
}

async fn check_discovery(mixed_sources: bool) -> Result<()> {
    let mut app = make_test_app().await;
    let rows: Vec<_> = (0..24)
        .map(|index| {
            let mut thread = overview_thread(
                ThreadId::new(),
                /*parent_thread_id*/ None,
                &format!("Task {index}"),
                ThreadStatus::NotLoaded,
            );
            if mixed_sources && (index == 0 || index >= 21) {
                thread.source = SessionSource::Exec;
            }
            if index == 23 {
                thread.name = None;
                thread.history_mode = ThreadHistoryMode::Paginated;
            }
            thread.created_at -= 24 - index;
            thread.updated_at += 24 - index;
            thread.recency_at = Some(thread.updated_at);
            thread
        })
        .collect();
    let ids: Vec<_> = rows
        .iter()
        .map(|row| ThreadId::from_string(&row.id).unwrap())
        .collect();
    let mut expected: HashMap<_, _> = rows
        .iter()
        .map(|thread| {
            (
                ThreadId::from_string(&thread.id).unwrap(),
                Some(thread.clone()),
            )
        })
        .collect();
    let reopened_pin_id =
        ThreadId::from_u128(/*value*/ 0xda7aba5e_0000_4000_8000_000000000001);
    let mut reopened_pin = overview_thread(
        reopened_pin_id,
        /*parent_thread_id*/ None,
        "Pinned after reopen",
        ThreadStatus::NotLoaded,
    );
    reopened_pin.updated_at = rows[0].updated_at + 11;
    reopened_pin.recency_at = Some(reopened_pin.updated_at);
    let reopened_recent: Vec<_> = (1..=10)
        .map(|rank| {
            let mut row = reopened_pin.clone();
            row.id = ThreadId::new().to_string();
            row.session_id = row.id.clone();
            row.updated_at -= rank;
            row.recency_at = Some(row.updated_at);
            row
        })
        .collect();
    let last_recent_id = ThreadId::from_string(&reopened_recent.last().unwrap().id)?;
    let shelf_id = ThreadId::new();
    let mut shelf = overview_thread(
        shelf_id,
        /*parent_thread_id*/ None,
        "Shelf",
        ThreadStatus::NotLoaded,
    );
    if mixed_sources {
        shelf.source = SessionSource::Exec;
    }
    let indexed_archive = overview_thread(
        ThreadId::new(),
        /*parent_thread_id*/ None,
        "Indexed archive",
        ThreadStatus::NotLoaded,
    );
    let cached_shelf = shelf.clone();
    let moving_id = ThreadId::new();
    let mut moving = shelf.clone();
    moving.id = moving_id.to_string();
    let moving_pin = moving.clone();
    let moved = Arc::new(AtomicBool::new(false));
    let server_moved = Arc::clone(&moved);
    let show_reopened_pin = Arc::new(AtomicBool::new(false));
    let expected_first_twenty: HashSet<_> = rows[1..21]
        .iter()
        .map(|row| ThreadId::from_string(&row.id).unwrap())
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
    let server_show_reopened_pin = Arc::clone(&show_reopened_pin);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let mut cursors = Vec::new();
        let mut created_first_pages = 0;
        let mut fail_loaded_list = mixed_sources;
        let mut fail_refresh = true;
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                continue;
            };
            let params = request.params.unwrap_or_default();
            let result = match request.method.as_str() {
                "initialize" => json!({"userAgent": "overview-test/1.0"}),
                "thread/loaded/list" if std::mem::take(&mut fail_loaded_list) => {
                    socket.send(Message::Text(json!({"id": request.id, "error": {"code": -32603, "message": "transient"}}).to_string().into())).await?;
                    continue;
                }
                "thread/loaded/list" => json!({"data": [], "nextCursor": null}),
                // SQLite can list the indexed archive. Only the rollout-aware listing
                // can page through to Shelf in the same source.
                "thread/list"
                    if params["archived"] == true
                        && params["sourceKinds"] == json!([])
                        && params["sortKey"] != "section_position"
                        && !mixed_sources =>
                {
                    assert!(params["currentAccountOnly"] == true);
                    let scans_rollouts = params["useStateDbOnly"] != true;
                    if params["cursor"] == "disk-only-archive" && scans_rollouts {
                        json!({"data": [&shelf], "nextCursor": null})
                    } else {
                        json!({
                            "data": [&indexed_archive],
                            "nextCursor": scans_rollouts.then_some("disk-only-archive"),
                        })
                    }
                }
                "thread/list" if params["archived"] == true => {
                    let interactive = params["sourceKinds"] == json!([]);
                    let pinned = params["sortKey"] == "section_position";
                    assert!(params["currentAccountOnly"] == true);
                    let found = mixed_sources && !interactive;
                    let mut data = if found { vec![&shelf] } else { vec![] };
                    if found && pinned && server_moved.load(Ordering::SeqCst) {
                        if std::mem::take(&mut fail_refresh) {
                            socket.send(Message::Text(json!({"id": request.id, "error":{"code":-32603,"message":"transient"}}).to_string().into())).await?;
                            continue;
                        }
                        data.push(&moving_pin);
                    }
                    json!({"data": data, "nextCursor": null})
                }
                "thread/list" => {
                    assert!(params["originators"].is_null());
                    if params["sortKey"] == "section_position" {
                        assert_eq!(params["sectionId"], codex_state::PINNED_THREAD_SECTION_ID);
                        let interactive = params["sourceKinds"] == json!([]);
                        let cursor = params["cursor"].as_str();
                        let reopened = server_show_reopened_pin.load(Ordering::SeqCst);
                        let data = if reopened && interactive && cursor.is_none() {
                            vec![reopened_pin.clone()]
                        } else if interactive && cursor == Some("pinned-page-2") {
                            vec![rows[1].clone()]
                        } else {
                            Vec::new()
                        };
                        socket
                            .send(Message::Text(
                                json!({
                                    "id": request.id,
                                    "result": {
                                        "data": data,
                                        "nextCursor": (!reopened && interactive && cursor.is_none())
                                            .then_some("pinned-page-2"),
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await?;
                        continue;
                    }
                    let limit = params["limit"].as_u64().unwrap() as usize;
                    if limit == 100 {
                        assert!(matches!(
                            params["sortKey"].as_str(),
                            Some("updated_at" | "created_at")
                        ));
                    } else {
                        assert_eq!(params["sortKey"], "recency_at");
                    }
                    assert!(params["searchTerm"].is_null());
                    {
                        let interactive = params["sourceKinds"] == json!([]);
                        let mut source_rows: Vec<_> = rows
                            .iter()
                            .filter(|row| matches!(row.source, SessionSource::Exec) != interactive)
                            .collect();
                        if params["sortKey"] == "created_at" {
                            if interactive && params["cursor"].is_null() {
                                created_first_pages += 1;
                            }
                            source_rows.sort_by_key(|row| std::cmp::Reverse(row.created_at));
                        }
                        if interactive && server_show_reopened_pin.load(Ordering::SeqCst) {
                            source_rows.insert(0, &reopened_pin);
                            if !mixed_sources {
                                drop(source_rows.splice(1..1, &reopened_recent));
                            }
                        }
                        let cursor = params["cursor"].as_str().unwrap_or("0").parse::<usize>()?;
                        if interactive && limit == 10 {
                            cursors.push(cursor);
                        }
                        if limit == 10 && !mixed_sources && interactive && cursors == [0, 10] {
                            socket.send(Message::Text(json!({"id": request.id, "error": {"code": -32603, "message": "transient"}}).to_string().into())).await?;
                            continue;
                        }
                        let end = (cursor + limit).min(source_rows.len());
                        json!({"data": source_rows[cursor..end], "nextCursor": (end < source_rows.len()).then(|| end.to_string())})
                    }
                }
                "thread/read" if params["threadId"] == shelf.id => {
                    socket.send(Message::Text(json!({"id": request.id, "error":{"code":-32603,"message":"cannot open"}}).to_string().into())).await?;
                    continue;
                }
                "thread/read" => {
                    assert_ne!(params["includeTurns"], true);
                    let thread = rows
                        .iter()
                        .chain(std::iter::once(&reopened_pin))
                        .chain(&reopened_recent)
                        .find(|thread| thread.id == params["threadId"])
                        .unwrap();
                    json!({"thread": thread, "readState": {"revision": "read", "firstUnread": null}})
                }
                "thread/turns/list" if params["threadId"] == rows[23].id => json!({"data": [{
                    "id":"latest", "status":"completed", "items":[{"type":"userMessage","id":"prompt",
                    "content":[{"type":"text","text":"A later prompt","textElements":[]}]},
                    {"type":"agentMessage","id":"reply","text":"A saved reply"}]
                }], "nextCursor":null}),
                "thread/turns/list" => panic!("overview requested legacy transcript: {params}"),
                "thread/archive" | "thread/delete" => {
                    socket.send(Message::Text(json!({"id": request.id, "error":{"code":-32603,"message":"try again"}}).to_string().into())).await?;
                    continue;
                }
                method => panic!("unexpected request: {method}"),
            };
            socket
                .send(Message::Text(
                    json!({"id": request.id, "result": result})
                        .to_string()
                        .into(),
                ))
                .await?;
        }
        // One switch to Created, one search typed in several edits, then the archive query.
        assert_eq!(created_first_pages, 3);
        Ok::<_, color_eyre::Report>(cursors)
    });
    let mut session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        crate::connect_remote_app_server(endpoint).await?,
        ThreadParamsMode::Remote,
    );
    let owner = session.backend_id();
    app.bind_test_backend(owner);
    app.backend_registry.connect(&session);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.refresh_agents_overview_threads(&session);
    if mixed_sources {
        let Some(AppEvent::AgentsOverviewThreadsLoaded { request_id, result }) = rx.recv().await
        else {
            panic!("expected failed initial discovery");
        };
        assert!(result.is_err());
        app.apply_agents_overview_thread_refresh(&session, request_id, result);
        {
            let state = app.agents_overview.view_state.lock().unwrap();
            assert!(state.refresh_failed && state.has_more);
        }
        app.show_more_agents_overview(&session);
    }
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    assert!(
        !app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .refresh_failed
    );
    assert_eq!(app.threads.overview.threads.len(), 10);
    assert_eq!(
        app.agents_overview.pins_by_backend[&session.backend_id()].shared,
        SharedPins::Listed(vec![ids[1]])
    );
    assert!(app.agents_overview.has_more(&app.backend_registry));
    let browse = app.threads.overview.threads.clone();
    let browse_rows = || browse.values().flatten().cloned().collect();
    let mut view = app.agents_overview_view(browse_rows(), Some(ids[4]));
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("TASK 23".into());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    assert_eq!(app.threads.overview.search_matches.len(), 1);
    view = app.agents_overview_view(browse_rows(), /*selected_thread_id*/ None);
    assert_eq!(view.thread_ids()[view.selected_index().unwrap()], ids[23]);
    let action = if mixed_sources {
        AgentsOverviewAction::Archive
    } else {
        AgentsOverviewAction::Delete
    };
    Box::pin(app.run_agents_overview_action(&mut tui, &mut session, ids[23], action)).await?;
    app.drain_archives(&mut tui, &mut session).await?;
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Task 23"));
    view.handle_key_event(KeyCode::Esc.into());
    assert_eq!(view.thread_ids()[view.selected_index().unwrap()], ids[4]);
    assert_eq!(app.threads.overview.threads, browse);
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("TASK 22".into());
    assert!(super::command_center::screen(&view, /*width*/ 100, /*height*/ 16).contains("All 10 "));
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    view = app.agents_overview_view(browse_rows(), /*selected_thread_id*/ None);
    let rendered = super::command_center::screen(&view, /*width*/ 100, /*height*/ 16);
    assert!(rendered.contains("All 11 "));
    assert!(rendered.contains("1 of 10"), "{rendered}"); // The pinned task has its own group.
    view.handle_key_event(KeyCode::Esc.into());

    // The newest-created task is outside the first screen in updated order.
    // Retain that screen and its selection while fetching the new first page.
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Task".into());
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    view = app.agents_overview_view(browse_rows(), Some(ids[12]));
    assert_eq!(view.thread_ids()[view.selected_index().unwrap()], ids[12]);
    assert!(!view.thread_ids().contains(&ids[23]));
    // A rescan must also recover a missed unarchive of a retained result.
    let stale = expected[&ids[23]].clone().unwrap();
    app.threads.overview.search_matches.insert(ids[23], stale);
    app.archive_agents_overview_thread(ids[23]);
    let old_id = app.agents_overview.search_id;
    view.handle_key_event(KeyCode::Tab.into());
    app.apply_agents_overview_search_page(
        old_id,
        owner,
        Vec::new(),
        Default::default(),
        /*ok*/ false,
    );
    assert_eq!(view.thread_ids()[view.selected_index().unwrap()], ids[12]);
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    view = app.agents_overview_view(browse_rows(), Some(ids[12]));
    let order: Vec<_> = view
        .visible_indices()
        .into_iter()
        .map(|index| view.rows[index].thread_id)
        .collect();
    assert_eq!(&order[..3], &[ids[1], ids[23], ids[22]]);
    assert_eq!(view.thread_ids()[view.selected_index().unwrap()], ids[12]);
    view.handle_key_event(KeyCode::Esc.into());
    assert_eq!(app.threads.overview.threads, browse);

    if mixed_sources {
        // Queue Show more behind a metadata refresh before the archive creates a vacancy.
        app.refresh_agents_overview_threads(&session);
        app.show_more_agents_overview(&session);
    }
    app.track_agents_overview_notification(&ServerNotification::ThreadArchived(
        ThreadArchivedNotification {
            thread_id: ids[0].to_string(),
        },
    ));
    app.remove_agents_overview_thread(ids[0]); // Duplicate local completion must not refill twice.
    expected.remove(&ids[0]);
    app.refresh_agents_overview_threads(&session);
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    if mixed_sources {
        finish_overview_refresh(&mut app, &session, &mut rx).await;
    } else {
        assert_eq!(app.threads.overview.threads.len(), 9);
        assert!(
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .refresh_failed
        );
        app.show_more_agents_overview(&session);
        finish_overview_refresh(&mut app, &session, &mut rx).await;
    }
    assert_eq!(app.threads.overview.threads.len(), 10);
    assert!(app.threads.overview.threads.contains_key(&ids[10]));
    let retained_id = ids[14];
    let mut retained = expected[&retained_id].clone().unwrap();
    retained.name = Some("Earlier task name".to_string());
    assert!(app.backend_registry.observe(owner, retained_id));
    app.threads
        .overview
        .threads
        .insert(retained_id, Some(retained));
    let other = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let other_owner = other.backend_id();
    if mixed_sources {
        let archived = ids[22];
        app.backend_registry.observe(owner, archived);
        app.track_agents_overview_notification(&ServerNotification::ThreadArchived(
            ThreadArchivedNotification {
                thread_id: archived.to_string(),
            },
        ));
        expected.remove(&archived);
    } else {
        app.show_more_agents_overview(&session);
    }
    assert!(
        app.agents_overview.active_refresh.is_some(),
        "Show more should load a page after the vacancy is filled"
    );
    assert_eq!(
        app.agents_overview.active_refresh.map(|(_, owner)| owner),
        Some(owner)
    );
    // The page may finish while another backend is displayed, or after returning.
    app.bind_test_backend(other_owner);
    if mixed_sources {
        app.backend_registry.connect(&other);
        assert!(app.backend_registry.request_handle(owner).is_some());
        app.start_agents_overview_refresh_for_backend(other_owner, other.request_handle());
        app.bind_test_backend(owner);
        finish_overview_refresh(&mut app, &session, &mut rx).await;
        finish_overview_refresh(&mut app, &session, &mut rx).await;
        assert!(app.agents_overview.initialized.contains(&other_owner));
    } else {
        finish_overview_refresh(&mut app, &other, &mut rx).await;
        app.bind_test_backend(owner);
    }
    app.backend_registry.disconnect(other_owner);
    other.shutdown().await?;
    assert_eq!(
        app.threads.overview.threads[&retained_id],
        expected[&retained_id]
    );
    assert_eq!(
        app.threads
            .overview
            .threads
            .keys()
            .copied()
            .collect::<HashSet<_>>(),
        expected_first_twenty
    );
    if !mixed_sources {
        app.agents_overview.refresh_recent_backends.insert(owner);
        app.refresh_agents_overview_threads(&session);
        finish_overview_refresh(&mut app, &session, &mut rx).await;
        assert_eq!(app.threads.overview.threads.len(), 20);
    }
    // Another client read this older, unloaded task while the center was closed.
    app.threads.overview.unread.insert(ids[19]);
    app.remove_agents_overview_thread(ids[1]);
    expected.remove(&ids[1]);
    app.refresh_agents_overview_threads(&session);
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    assert!(!app.threads.overview.unread.contains(&ids[19]));
    assert_eq!(app.threads.overview.threads.len(), 20);
    assert!(app.threads.overview.threads.contains_key(&ids[21]));
    for &id in &ids[2..22] {
        app.remove_agents_overview_thread(id);
        expected.remove(&id);
    }
    assert!(app.threads.overview.threads.is_empty());
    app.refresh_agents_overview_threads(&session);
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    assert_eq!(app.threads.overview.threads, expected);
    assert!(!app.agents_overview.has_more(&app.backend_registry));
    if !mixed_sources {
        app.agents_overview.refresh_recent_backends.insert(owner);
        app.refresh_agents_overview_threads(&session);
        finish_overview_refresh(&mut app, &session, &mut rx).await;
        assert!(!app.agents_overview.has_more(&app.backend_registry));
    }
    let old = app.threads.overview.threads[&ids[23]].as_ref().unwrap();
    assert_eq!(old.preview, "Task 23");
    assert_eq!(
        app.agents_overview_details(old, &HashMap::new())
            .latest_prompt
            .as_deref(),
        Some("A later prompt")
    );
    assert_eq!(
        app.threads
            .overview
            .last_messages
            .get(&ids[23])
            .map(String::as_str),
        Some("A saved reply")
    );
    // Another CLI inserts a matching session ahead of the exhausted browse cursor.
    show_reopened_pin.store(true, Ordering::SeqCst);
    view.handle_key_event(KeyCode::Char('/').into());
    for c in "DA7ABA5E-0000-4000".chars() {
        view.handle_key_event(KeyCode::Char(c).into());
    }
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    assert_eq!(
        app.threads
            .overview
            .search_matches
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [reopened_pin_id],
    );
    view.handle_key_event(KeyCode::Esc.into());
    app.threads.overview.threads.clear();
    app.agents_overview.pins_by_backend =
        [(session.backend_id(), OverviewPins::shared(Vec::new()))].into();
    app.agents_overview.refill_by_backend.clear();
    app.agents_overview.refresh_recent_backends.insert(owner);
    app.refresh_agents_overview_threads(&session);
    finish_overview_refresh(&mut app, &session, &mut rx).await;
    assert_eq!(
        app.agents_overview.pins_by_backend[&session.backend_id()].shared,
        SharedPins::Listed(vec![reopened_pin_id])
    );
    assert!(app.threads.overview.threads.contains_key(&reopened_pin_id));
    if !mixed_sources {
        assert!(!app.threads.overview.threads.contains_key(&last_recent_id));
        assert!(app.agents_overview.has_more(&app.backend_registry));
        app.show_more_agents_overview(&session);
        finish_overview_refresh(&mut app, &session, &mut rx).await;
        assert!(app.threads.overview.threads.contains_key(&last_recent_id));
    } else {
        assert!(!app.agents_overview.has_more(&app.backend_registry));
    }
    view.handle_key_event(KeyCode::Char('/').into());
    // The cached active copy predates an archive by a different process.
    app.threads
        .overview
        .threads
        .insert(shelf_id, Some(cached_shelf));
    if mixed_sources {
        // This client released the launch task before the other client saved and archived it.
        app.threads.overview.unused_startup_thread = Some((owner, shelf_id));
        app.remove_agents_overview_thread(shelf_id);
    }
    view.handle_paste("Shelf".into());
    finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
    assert!(app.threads.overview.archived_threads.contains(&shelf_id));
    assert!(!app.threads.overview.threads.contains_key(&shelf_id));
    assert_eq!(
        app.threads.overview.archived_pins.contains(&shelf_id),
        mixed_sources
    );
    if mixed_sources {
        // The first active pin belongs after the existing archived pin. Refresh
        // that order even when the scan is exhausted and the screen is full.
        app.backend_registry.observe(owner, moving_id);
        app.threads.overview.threads.insert(moving_id, Some(moving));
        app.agents_overview.pins_by_backend.insert(
            owner,
            OverviewPins::shared(vec![moving_id, reopened_pin_id]),
        );
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .history
            .as_mut()
            .unwrap()
            .target = 1;
        moved.store(true, Ordering::SeqCst);
        app.archive_agents_overview_thread(moving_id);
        app.repaint_agents_overview();
        finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
        view = app.agents_overview_view(Vec::new(), Some(moving_id));
        assert!(
            super::command_center::screen(&view, /*width*/ 100, /*height*/ 16)
                .contains("Show more (retry)")
        );
        view.load_search_matches(/*additional*/ 10);
        finish_history_search(&mut app, &mut tui, &mut session, &mut rx).await?;
        assert_eq!(app.threads.overview.archived_pins, [shelf_id, moving_id]);
        let state = app.agents_overview.view_state.lock().unwrap();
        let search = state.history.as_ref().unwrap();
        assert_eq!(search.target, 1);
        assert!(!search.cursor.has_more());
    }
    // First block switching with a pending permission, then let the read fail.
    app.threads.pending_server_profiles.insert(
        reopened_pin_id,
        crate::app_event::PermissionProfileSelection {
            profile_id: "pending".into(),
            approval_policy: None,
            approvals_reviewer: None,
            display_label: "pending".into(),
        },
    );
    for _ in 0..2 {
        view = app.agents_overview_view(Vec::new(), Some(shelf_id));
        assert!(view.rows[view.selected_index().unwrap()].archived);
        view.handle_key_event(KeyCode::Enter.into());
        let event = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|e| matches!(e, AppEvent::SelectAgentsOverviewThread { thread_id } if *thread_id == shelf_id))
            .expect("open selected archive");
        Box::pin(app.handle_event(&mut tui, &mut session, event)).await?;
        app.threads.pending_server_profiles.remove(&reopened_pin_id);
        assert_eq!(
            app.agents_overview.view_state.lock().unwrap().search,
            "Shelf"
        );
        assert!(app.threads.overview.archived_threads.contains(&shelf_id));
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
    }
    session.shutdown().await?;
    assert_eq!(
        server.await??,
        if mixed_sources {
            vec![0, 0, 10, 0]
        } else {
            // Show more buffers page three before reopening. The refill uses that buffer.
            vec![0, 10, 10, 20, 0, 0, 0, 10]
        }
    );
    Ok(())
}

#[tokio::test]
async fn query_changes_keep_known_archives_out_of_delayed_dashboard_pages() -> Result<()> {
    use crate::app::agents_overview_discovery::HistoryCursor;
    use crate::app::agents_overview_discovery::HistorySearch;
    use crate::app::agents_overview_discovery::HistorySort;

    let mut app = make_test_app().await;
    let session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let owner = session.backend_id();
    app.bind_test_backend(owner);
    app.backend_registry.connect(&session);
    let id = ThreadId::new();
    let thread = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Archived task",
        ThreadStatus::NotLoaded,
    );
    let scan = Uuid::new_v4();
    app.agents_overview.search_id = scan;
    app.agents_overview.view_state.lock().unwrap().history = Some(HistorySearch {
        id: scan,
        scan_id: scan,
        ..Default::default()
    });
    app.backend_registry.observe(owner, id);
    app.threads.overview.unused_startup_thread = Some((owner, id));
    app.remove_agents_overview_thread(id);
    app.track_agents_overview_notification(&ServerNotification::ThreadArchived(
        ThreadArchivedNotification {
            thread_id: id.to_string(),
        },
    ));
    assert!(app.threads.overview.archived_threads.contains(&id));

    // A match first discovered in archived search has only the archive marker.
    app.threads.overview.removed_threads.remove(&id);
    app.threads
        .overview
        .search_matches
        .insert(id, thread.clone());

    // Editing the query evicts cached rows, not the known lifecycle state.
    let next_scan = Uuid::new_v4();
    app.agents_overview.view_state.lock().unwrap().history = Some(HistorySearch {
        id: next_scan,
        scan_id: next_scan,
        ..Default::default()
    });
    app.search_agents_overview(
        crate::tui::FrameRequester::test_dummy(),
        &session,
        next_scan,
        /*limit*/ 10,
    );
    assert!(app.threads.overview.search_matches.is_empty());
    assert!(app.threads.overview.archived_threads.contains(&id));

    // This active dashboard page predates discovering the archive.
    let refresh_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((refresh_id, owner));
    app.apply_agents_overview_thread_refresh(
        &session,
        refresh_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            threads: HashMap::from([(id, Some((thread.clone(), false, /*latest_prompt*/ None)))]),
            last_messages: HashMap::new(),
            recent_seed_complete: true,
            discovery: None,
            pinned_thread_ids: None,
        }),
    );
    assert!(!app.threads.overview.threads.contains_key(&id));
    assert!(app.threads.overview.archived_threads.contains(&id));

    let frames = crate::tui::FrameRequester::test_dummy();
    let key = (owner, HistorySort::Updated, 10, true);
    let view_state = app.agents_overview.view_state.clone();
    let bind = |rows| {
        let mut state = view_state.lock().unwrap();
        let search = state.history.as_mut().unwrap();
        search.starts.bind(key, frames.clone(), async move {
            Ok((rows, true, HistoryCursor::default()))
        })
    };
    bind(Vec::new()).ready().await.unwrap();

    // A status update from another backend leaves this backend's first page warm.
    let other_id = ThreadId::new();
    app.backend_registry.observe(BackendId::new(), other_id);
    app.track_agents_overview_notification(&ServerNotification::ThreadStatusChanged(
        codex_app_server_protocol::ThreadStatusChangedNotification {
            thread_id: other_id.to_string(),
            status: ThreadStatus::Idle,
        },
    ));
    let rows = vec![(thread.clone(), false)];
    assert!(bind(rows.clone()).ready().await.unwrap().0.is_empty());

    // A fresh active search page can observe another process restoring it.
    app.apply_agents_overview_search_page(
        next_scan,
        owner,
        vec![(thread, false)],
        HistoryCursor::default(),
        /*ok*/ true,
    );
    assert!(!app.threads.overview.archived_threads.contains(&id));
    assert!(app.threads.overview.search_matches.contains_key(&id));
    assert_eq!(bind(rows.clone()).ready().await.unwrap().0, rows);
    app.track_agents_overview_notification(&ServerNotification::ThreadSettingsUpdated(
        codex_app_server_protocol::ThreadSettingsUpdatedNotification {
            thread_id: id.to_string(),
            thread_settings: crate::app::app_server_event_targets::tests::test_thread_settings(),
        },
    ));
    assert!(bind(Vec::new()).ready().await.unwrap().0.is_empty());
    app.agents_overview.view_state.lock().unwrap().history = None;
    session.shutdown().await?;
    Ok(())
}

async fn finish_history_search(
    app: &mut App,
    tui: &mut crate::tui::Tui,
    session: &mut AppServerSession,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    while app
        .agents_overview
        .view_state
        .lock()
        .unwrap()
        .history
        .as_ref()
        .is_some_and(|s| s.loading)
    {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await?
            .expect("search event");
        app.handle_event(tui, session, event).await?;
    }
    Ok(())
}

#[tokio::test]
async fn relevance_reranks_on_show_more_without_paging_again_for_a_visible_pin() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let owner = BackendId::new();
    let (mut cloud, mut commands, _server_events) =
        overview_session_stub(owner, ThreadParamsMode::Cloud);
    app.bind_test_backend(owner);
    app.backend_registry.connect(&cloud);

    // Newest first. The exact title is on page two, followed by a cached dashboard row.
    let ids: [_; 21] = std::array::from_fn(|_| ThreadId::new());
    let rows: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let title = match i {
                0 => "Preview only",
                1 => "Contains needle",
                2 => "Needle newer",
                3 => "needle older",
                19 => "NEEDLE",
                20 => "Cached needle",
                _ => "Other",
            };
            let mut row = overview_thread(
                id,
                /*parent_thread_id*/ None,
                title,
                ThreadStatus::NotLoaded,
            );
            row.preview = "needle".into();
            row.updated_at -= i as i64;
            row
        })
        .collect();
    let [metadata, contains, newer, older, .., exact, pin] = ids;
    let mut cached = rows[20].clone();
    app.threads
        .overview
        .threads
        .insert(pin, Some(cached.clone()));
    let mut view = app.agents_overview_view(vec![cached.clone()], Some(pin));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("nEeDlE".into());
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    for (cursor, data, next) in [
        (None, &rows[..10], Some("next")),
        (Some("next"), &rows[10..], None),
    ] {
        let serve_page = async {
            next_cloud_page(&mut commands, cursor)
                .await
                .response
                .send(Ok(Ok(json!({"data":data, "nextCursor":next}))))
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(
                finish_history_search(&mut app, &mut tui, &mut cloud, &mut events),
                serve_page
            );
            result
        })
        .await??;
        assert_eq!(app.overview_selected_thread_id(), Some(newer));
        let view = app.agents_overview_view(vec![cached.clone()], Some(newer));
        let order: Vec<_> = view
            .visible_indices()
            .into_iter()
            .map(|i| view.rows[i].thread_id)
            .collect();
        let rendered = super::command_center::screen(&view, /*width*/ 88, /*height*/ 40);
        assert_eq!(
            rendered.contains("Show more matches"),
            next.is_some(),
            "{rendered}"
        );
        if next.is_some() {
            assert_eq!(&order[..5], &[newer, older, contains, pin, metadata]);
            assert_eq!(order.len(), 11);
            // A live rename can outrank the selection after the first fill.
            cached.name = Some("Needle".into());
            app.threads
                .overview
                .threads
                .insert(pin, Some(cached.clone()));
            app.repaint_agents_overview();
            assert_eq!(app.overview_selected_thread_id(), Some(newer));
            // Pin the cached row before encountering it again at the end of page two.
            app.agents_overview
                .pins_by_backend
                .insert(owner, OverviewPins::shared(vec![pin]));
            app.repaint_agents_overview();
            assert_eq!(app.overview_selected_thread_id(), Some(newer));
            view.load_search_matches(/*additional*/ 10);
        } else {
            assert_eq!(&order[..6], &[pin, exact, newer, older, contains, metadata]);
            assert_eq!(order.len(), 21);
        }
    }

    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let opened = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AppEvent::SelectAgentsOverviewThread { thread_id } => Some(thread_id),
        _ => None,
    });
    assert_eq!(opened, Some(newer));
    Ok(())
}

async fn next_open(commands: &mut mpsc::Receiver<ChannelCommand>) -> Option<ChannelCommand> {
    // With time paused, a timeout lets all queued workers run without polling CloudRows::next.
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), commands.recv())
        .await
        .ok()
        .flatten()
}

async fn next_cloud_page(
    commands: &mut mpsc::Receiver<ChannelCommand>,
    cursor: Option<&str>,
) -> ChannelCommand {
    let command = commands.recv().await.expect("Cloud inventory page");
    let ChannelOperation::Request(request) = &command.operation else {
        panic!("expected a Cloud request");
    };
    let ClientRequest::ThreadList { params, .. } = request.as_ref() else {
        panic!("expected thread/list");
    };
    assert_eq!(params.sort_key, Some(ThreadSortKey::UpdatedAt));
    assert_eq!(params.cursor.as_deref(), cursor);
    assert_eq!(params.source_kinds, Some(Vec::new()));
    assert_eq!(
        params.originators.as_deref(),
        Some(["codex_cloud".to_string(), "codex_work_cca".to_string()].as_slice())
    );
    command
}
async fn reject_cloud_pinned_list(commands: &mut mpsc::Receiver<ChannelCommand>) {
    let command = commands.recv().await.expect("Cloud pinned threads");
    assert!(matches!(
        command.operation,
        ChannelOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadList { params, .. }
                if params.sort_key == Some(ThreadSortKey::SectionPosition))
    ));
    command
        .response
        .send(Ok(Err(cloud_pinned_list_error())))
        .unwrap();
}
async fn next_cloud_overview_list(commands: &mut mpsc::Receiver<ChannelCommand>) -> ChannelCommand {
    reject_cloud_pinned_list(commands).await;
    let loaded = commands.recv().await.expect("Cloud loaded threads");
    assert!(matches!(
        loaded.operation,
        ChannelOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadLoadedList { .. })
    ));
    loaded
        .response
        .send(Ok(Ok(json!({"data": [], "nextCursor": null}))))
        .unwrap();
    next_cloud_page(commands, /*cursor*/ None).await
}
fn cloud_pinned_list_error() -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32601,
        message: "Thread sections are not enabled.".to_string(),
        data: None,
    }
}
