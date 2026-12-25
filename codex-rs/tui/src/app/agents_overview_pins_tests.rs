#![cfg(test)]

use super::*;
use crate::app::agents_overview::tests::overview_session_stub;
use crate::app::agents_overview::tests::overview_thread;
use crate::app_server_session::ThreadParamsMode;
use codex_app_server_protocol::ThreadStatus::Idle;
use pretty_assertions::assert_eq;

impl OverviewPins {
    pub(in crate::app) fn shared(ids: Vec<ThreadId>) -> Self {
        Self {
            shared: SharedPins::Listed(ids),
            ..Self::default()
        }
    }
}

#[tokio::test(start_paused = true)]
async fn inventory_retries_slow_pins_and_rechecks_cached_rows() {
    let [slow, waiting, cached] = std::array::from_fn(|_| ThreadId::new());
    let stalled = [slow].into_iter().chain((0..7).map(|_| ThreadId::new()));
    let mut device = DevicePins {
        file: PathBuf::new(),
        ids: stalled.chain([waiting, cached]).collect(),
        checks: HashMap::new(),
    };
    let mut page = AgentsOverviewDiscovery::default();
    let mut row = overview_thread(cached, /*parent_thread_id*/ None, "Cached", Idle);
    row.originator = Some("codex_cloud".into());
    let mut threads = OverviewThreads::from([(cached, Some((row, false, None)))]);
    let refresh_all = true;
    let due_only = false;
    let start = Instant::now();
    let mut requests = Vec::new();
    let stall = |id| {
        requests.push(id);
        std::future::pending()
    };
    device
        .resolve([cached].into(), &mut threads, &mut page, refresh_all, stall)
        .await;
    assert_eq!(start.elapsed(), Duration::from_secs(/*secs*/ 2));
    assert_eq!(requests, device.ids[..8]);
    requests.clear();
    threads.clear();
    tokio::time::advance(Duration::from_secs(/*secs*/ 8)).await;
    let mut recovered = overview_thread(slow, /*parent_thread_id*/ None, "Recovered", Idle);
    recovered.originator = Some("codex_cloud".into());
    let recover = |id| {
        requests.push(id);
        std::future::ready(Ok((id == slow).then(|| (recovered.clone(), true))))
    };
    device
        .resolve([cached].into(), &mut threads, &mut page, due_only, recover)
        .await;
    let expected = [(slow, Some((recovered, true, None)))];
    assert_eq!(threads, OverviewThreads::from(expected));
    assert_eq!(requests.len(), 8);
    assert_eq!(requests[0], waiting);
    device.ids.retain(|&id| id == slow || id == cached);
    assert!(page.unavailable_cloud_pins.is_empty());

    // A missed archive must be confirmed by a direct read, never by a failed lookup.
    for (delay, available, unavailable) in [
        (50, Err(color_eyre::eyre::eyre!("offline")), vec![]),
        (10, Ok(None), vec![cached]),
    ] {
        tokio::time::advance(Duration::from_secs(delay)).await;
        let mut reply = Some(available);
        let check = |id| {
            assert_eq!(id, cached);
            std::future::ready(reply.take().unwrap())
        };
        device
            .resolve([cached].into(), &mut threads, &mut page, due_only, check)
            .await;
        assert!(reply.is_none());
        assert_eq!(page.unavailable_cloud_pins, unavailable);
    }
    assert_eq!(device.ids, [slow, cached]);
}
