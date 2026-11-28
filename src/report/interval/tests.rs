use super::*;
use crate::db::{init_db, run_migrations};

fn event(start_ms: i64, active_ms: i64, passive_ms: i64, idle_ms: i64) -> EventInterval {
    EventInterval {
        source_start_ms: start_ms,
        start_ms,
        app_id: "code".to_string(),
        title: String::new(),
        category: Category::Productive,
        project: None,
        active_ms,
        passive_ms,
        idle_ms,
        agent_ms: Some(active_ms),
        keystrokes: 101,
        mouse_clicks: 11,
        scroll_events: 7,
        mouse_distance: 503,
        granular: GranularInput::default(),
        jiggler_detected: false,
    }
}

#[test]
fn clipping_uses_half_open_boundaries() {
    let event = event(60_000, 60_000, 0, 0);

    assert!(event.clone().clip(120_000, 180_000).is_none());
    assert!(event.clone().clip(0, 60_000).is_none());
    assert_eq!(
        event.clip(90_000, 180_000).expect("overlap").total_ms(),
        30_000
    );
}

#[test]
fn minute_slices_conserve_duration_and_counters() {
    let event = event(30_000, 40_000, 20_000, 60_000);

    let slices = event.minute_slices();

    assert_eq!(slices.len(), 3);
    assert_eq!(
        slices.iter().map(EventInterval::total_ms).sum::<i64>(),
        120_000
    );
    assert_eq!(
        slices.iter().map(|slice| slice.active_ms).sum::<i64>(),
        40_000
    );
    assert_eq!(
        slices.iter().map(|slice| slice.passive_ms).sum::<i64>(),
        20_000
    );
    assert_eq!(
        slices.iter().map(|slice| slice.idle_ms).sum::<i64>(),
        60_000
    );
    assert_eq!(
        slices.iter().map(|slice| slice.keystrokes).sum::<i64>(),
        101
    );
}

#[test]
fn loader_rounds_fractional_durations_without_changing_total_span() {
    let mut conn = Connection::open_in_memory().expect("database");
    init_db(&conn).expect("schema");
    run_migrations(&mut conn, &Config::default()).expect("migrations");
    conn.execute_batch(
        "INSERT INTO events (
             timestamp, app_id, title, category, active_ms, passive_ms, idle_ms, agent_ms,
             keystrokes
         ) VALUES
             ('2026-09-04T23:59:59.999+00:00', 'prime-agent-reconstructed', '',
              'productive', 0.6, 0.6, 0.6, 0.6, 18.6),
             ('2026-09-05T00:00:00.001+00:00', 'prime-agent-reconstructed', '',
              'productive', 0.4, 0.4, 0.4, 0.6, 18.4);",
    )
    .expect("fractional reconstructed events");

    let events = load_overlapping(
        &conn,
        "2026-09-05T00:00:00+00:00",
        "2026-09-06T00:00:00+00:00",
    )
    .expect("load fractional durations");

    assert_eq!(events.len(), 2, "the fractional predecessor still overlaps");
    assert_eq!(
        events[0].total_ms(),
        1,
        "the predecessor is clipped at midnight"
    );
    assert_eq!(events[0].active_ms, 1);
    assert_eq!(events[0].passive_ms, 0);
    assert_eq!(events[0].idle_ms, 0);
    assert_eq!(events[0].agent_ms, Some(1));
    assert_eq!(events[0].keystrokes, 10);
    assert_eq!(events[1].total_ms(), 1);
    assert_eq!(events[1].active_ms, 0);
    assert_eq!(events[1].passive_ms, 1);
    assert_eq!(events[1].idle_ms, 0);
    assert_eq!(events[1].agent_ms, Some(1));
    assert_eq!(events[1].keystrokes, 18);
}

#[test]
fn loader_includes_the_single_overlapping_predecessor() {
    let mut conn = Connection::open_in_memory().expect("database");
    init_db(&conn).expect("schema");
    run_migrations(&mut conn, &Config::default()).expect("migrations");
    conn.execute(
        "INSERT INTO events (timestamp, app_id, title, category, active_ms, idle_ms)
         VALUES ('2026-01-01T23:59:00+00:00', 'code', '', 'productive', 120000, 0)",
        [],
    )
    .expect("event");

    let events = load_overlapping(
        &conn,
        "2026-01-02T00:00:00+00:00",
        "2026-01-03T00:00:00+00:00",
    )
    .expect("load");

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].start_ms, 1_767_312_000_000);
    assert_eq!(events[0].total_ms(), 60_000);
}

#[test]
fn minute_slices_telescope_each_presence_dimension_with_tiny_counts() {
    let event = event(59_999, 1, 1, 1);

    let slices = event.minute_slices();

    assert_eq!(slices.len(), 2);
    assert_eq!(slices.iter().map(|slice| slice.active_ms).sum::<i64>(), 1);
    assert_eq!(slices.iter().map(|slice| slice.passive_ms).sum::<i64>(), 1);
    assert_eq!(slices.iter().map(|slice| slice.idle_ms).sum::<i64>(), 1);
}

#[test]
fn complementary_clips_telescope_each_presence_dimension() {
    let event = event(0, 1, 1, 1);

    let left = event.clone().clip(0, 1).expect("left clip");
    let right = event.clone().clip(1, 3).expect("right clip");

    assert_eq!(left.active_ms + right.active_ms, event.active_ms);
    assert_eq!(left.passive_ms + right.passive_ms, event.passive_ms);
    assert_eq!(left.idle_ms + right.idle_ms, event.idle_ms);
}

#[test]
fn every_partition_conserves_each_presence_dimension_and_slice_duration() {
    for total in 1..=24 {
        for active in 0..=total {
            for passive in 0..=total - active {
                let idle = total - active - passive;
                let event = event(0, active, passive, idle);
                let mut allocated = (0, 0, 0);
                for start in 0..total {
                    let slice = event.slice(start, start + 1);
                    assert_eq!(slice.total_ms(), 1, "{active}/{passive}/{idle} at {start}");
                    allocated.0 += slice.active_ms;
                    allocated.1 += slice.passive_ms;
                    allocated.2 += slice.idle_ms;
                }
                assert_eq!(allocated, (active, passive, idle));
            }
        }
    }
}

#[test]
fn arbitrary_slice_boundaries_conserve_presence() {
    let event = event(0, 7, 5, 11);
    let boundaries = [0, 1, 4, 9, 10, 17, 23];
    let slices = boundaries
        .windows(2)
        .map(|bounds| event.slice(bounds[0], bounds[1]))
        .collect::<Vec<_>>();

    assert!(
        slices
            .iter()
            .zip(boundaries.windows(2))
            .all(|(slice, bounds)| { slice.total_ms() == bounds[1] - bounds[0] })
    );
    assert_eq!(slices.iter().map(|slice| slice.active_ms).sum::<i64>(), 7);
    assert_eq!(slices.iter().map(|slice| slice.passive_ms).sum::<i64>(), 5);
    assert_eq!(slices.iter().map(|slice| slice.idle_ms).sum::<i64>(), 11);
}

#[test]
fn agent_wait_is_capped_by_non_active_time() {
    let mut event = event(0, 60_000, 90_000, 150_000);

    event.agent_ms = Some(600_000);
    assert_eq!(event.agent_wait_ms(), 240_000);

    event.agent_ms = Some(100_000);
    assert_eq!(event.agent_wait_ms(), 100_000);

    event.agent_ms = None;
    assert_eq!(event.agent_wait_ms(), 0);

    event.agent_ms = Some(-5);
    assert_eq!(event.agent_wait_ms(), 0);
}
