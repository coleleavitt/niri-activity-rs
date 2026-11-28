use std::str::FromStr;

use chrono::{DateTime, FixedOffset, Utc};
use rusqlite::{Connection, params};

use crate::config::{Category, Config};
use crate::error::Error;

// Visible to the rest of `report` so sibling modules can build intervals in
// their own tests without duplicating the granular-counter type.
pub(super) mod input;
mod presence;
use input::{GranularInput, proportional_between};

const MS_PER_MINUTE: i64 = 60_000;

/// Longest focus session the loader will accept from the database.
///
/// Every report surface expands an interval minute by minute, so a corrupt
/// duration turns into an allocation proportional to that duration: one year
/// is already 525,600 slices. A real session cannot outlive a year of wall
/// clock, so a longer one is malformed evidence. Dropping it undercounts one
/// row, while trusting it can exhaust memory during an open-ended report.
const MAX_EVENT_SPAN_MS: i64 = 366 * 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone)]
pub(super) struct EventInterval {
    pub(super) source_start_ms: i64,
    pub(super) start_ms: i64,
    pub(super) app_id: String,
    pub(super) title: String,
    pub(super) category: Category,
    pub(super) project: Option<String>,
    pub(super) active_ms: i64,
    pub(super) passive_ms: i64,
    pub(super) idle_ms: i64,
    pub(super) agent_ms: Option<i64>,
    pub(super) keystrokes: i64,
    pub(super) mouse_clicks: i64,
    pub(super) scroll_events: i64,
    pub(super) mouse_distance: i64,
    pub(super) granular: GranularInput,
    pub(super) jiggler_detected: bool,
}

impl EventInterval {
    pub(super) fn total_ms(&self) -> i64 {
        self.active_ms
            .saturating_add(self.passive_ms)
            .saturating_add(self.idle_ms)
    }

    pub(super) fn end_ms(&self) -> i64 {
        self.start_ms.saturating_add(self.total_ms())
    }

    /// Passive or idle time covered by agent work, i.e. the user waiting on
    /// an agent. Never exceeds the interval's non-active time.
    pub(super) fn agent_wait_ms(&self) -> i64 {
        self.agent_ms
            .unwrap_or(0)
            .max(0)
            .min(self.passive_ms.saturating_add(self.idle_ms))
    }

    pub(super) fn local_start(&self, config: &Config) -> Option<DateTime<FixedOffset>> {
        DateTime::<Utc>::from_timestamp_millis(self.start_ms).map(|utc| config.to_local(utc))
    }

    pub(super) fn minute_slices(&self) -> Vec<Self> {
        let mut slices = Vec::new();
        let end_ms = self.end_ms();
        let mut cursor = self.start_ms;
        while cursor < end_ms {
            let next_boundary = cursor
                .div_euclid(MS_PER_MINUTE)
                .saturating_add(1)
                .saturating_mul(MS_PER_MINUTE);
            let slice_end = next_boundary.min(end_ms);
            slices.push(self.slice(cursor, slice_end));
            cursor = slice_end;
        }
        slices
    }

    fn clip(self, window_start_ms: i64, window_end_ms: i64) -> Option<Self> {
        let clip_start = self.start_ms.max(window_start_ms);
        let clip_end = self.end_ms().min(window_end_ms);
        (clip_start < clip_end).then(|| self.slice(clip_start, clip_end))
    }

    fn slice(&self, slice_start_ms: i64, slice_end_ms: i64) -> Self {
        let total_ms = self.total_ms();
        let start_offset = slice_start_ms.saturating_sub(self.start_ms);
        let end_offset = slice_end_ms.saturating_sub(self.start_ms);
        let slice_total = slice_end_ms.saturating_sub(slice_start_ms);
        let presence_at = |offset: i64| {
            let elapsed = offset.clamp(0, total_ms);
            let active = proportional_at(self.active_ms, elapsed, total_ms);
            let remaining = elapsed.saturating_sub(active);
            let passive_idle = self.passive_ms.saturating_add(self.idle_ms);
            let passive = proportional_at(self.passive_ms, remaining, passive_idle);
            (active, passive, remaining.saturating_sub(passive))
        };
        let start_presence = presence_at(start_offset);
        let end_presence = presence_at(end_offset);
        let active_ms = end_presence.0.saturating_sub(start_presence.0);
        let passive_ms = end_presence.1.saturating_sub(start_presence.1);
        let idle_ms = slice_total
            .saturating_sub(active_ms)
            .saturating_sub(passive_ms);

        Self {
            source_start_ms: self.source_start_ms,
            start_ms: slice_start_ms,
            app_id: self.app_id.clone(),
            title: self.title.clone(),
            category: self.category,
            project: self.project.clone(),
            active_ms,
            passive_ms,
            idle_ms,
            agent_ms: self
                .agent_ms
                .map(|agent_ms| proportional_between(agent_ms, start_offset, end_offset, total_ms)),
            keystrokes: proportional_between(self.keystrokes, start_offset, end_offset, total_ms),
            mouse_clicks: proportional_between(
                self.mouse_clicks,
                start_offset,
                end_offset,
                total_ms,
            ),
            scroll_events: proportional_between(
                self.scroll_events,
                start_offset,
                end_offset,
                total_ms,
            ),
            mouse_distance: proportional_between(
                self.mouse_distance,
                start_offset,
                end_offset,
                total_ms,
            ),
            granular: self.granular.slice(start_offset, end_offset, total_ms),
            jiggler_detected: self.jiggler_detected,
        }
    }
}

fn proportional_at(value: i64, offset: i64, total: i64) -> i64 {
    if value <= 0 || total <= 0 || offset <= 0 {
        return 0;
    }
    let numerator = i128::from(value) * i128::from(offset.min(total));
    i64::try_from(numerator / i128::from(total)).unwrap_or(i64::MAX)
}

pub(super) fn load_overlapping(
    conn: &Connection,
    window_start: &str,
    window_end: &str,
) -> Result<Vec<EventInterval>, Error> {
    let window_start_ms = parse_timestamp(window_start)?;
    let window_end_ms = parse_timestamp(window_end)?;
    if window_end_ms <= window_start_ms {
        return Ok(Vec::new());
    }

    let mut stmt = conn.prepare(
        "SELECT id, timestamp, app_id, COALESCE(title,''), category,
                CAST(ROUND(active_ms) AS INTEGER),
                CAST(ROUND(active_ms + COALESCE(passive_ms,0)) AS INTEGER)
                    - CAST(ROUND(active_ms) AS INTEGER),
                CAST(ROUND(active_ms + COALESCE(passive_ms,0) + idle_ms) AS INTEGER)
                    - CAST(ROUND(active_ms + COALESCE(passive_ms,0)) AS INTEGER),
                CAST(ROUND(agent_ms) AS INTEGER),
                CAST(ROUND(keystrokes) AS INTEGER),
                CAST(ROUND(mouse_clicks) AS INTEGER),
                CAST(ROUND(scroll_events) AS INTEGER),
                CAST(ROUND(mouse_distance) AS INTEGER),
                CAST(ROUND(jiggler_detected) AS INTEGER), project,
                CAST(ROUND(backspace_count) AS INTEGER),
                CAST(ROUND(modifier_count) AS INTEGER),
                CAST(ROUND(left_clicks) AS INTEGER),
                CAST(ROUND(right_clicks) AS INTEGER),
                CAST(ROUND(middle_clicks) AS INTEGER),
                CAST(ROUND(scroll_up) AS INTEGER),
                CAST(ROUND(scroll_down) AS INTEGER),
                CAST(ROUND(scroll_horizontal) AS INTEGER)
           FROM events
          WHERE timestamp >= ?1 AND timestamp < ?2
         UNION ALL
         SELECT id, timestamp, app_id, COALESCE(title,''), category,
                CAST(ROUND(active_ms) AS INTEGER),
                CAST(ROUND(active_ms + COALESCE(passive_ms,0)) AS INTEGER)
                    - CAST(ROUND(active_ms) AS INTEGER),
                CAST(ROUND(active_ms + COALESCE(passive_ms,0) + idle_ms) AS INTEGER)
                    - CAST(ROUND(active_ms + COALESCE(passive_ms,0)) AS INTEGER),
                CAST(ROUND(agent_ms) AS INTEGER),
                CAST(ROUND(keystrokes) AS INTEGER),
                CAST(ROUND(mouse_clicks) AS INTEGER),
                CAST(ROUND(scroll_events) AS INTEGER),
                CAST(ROUND(mouse_distance) AS INTEGER),
                CAST(ROUND(jiggler_detected) AS INTEGER), project,
                CAST(ROUND(backspace_count) AS INTEGER),
                CAST(ROUND(modifier_count) AS INTEGER),
                CAST(ROUND(left_clicks) AS INTEGER),
                CAST(ROUND(right_clicks) AS INTEGER),
                CAST(ROUND(middle_clicks) AS INTEGER),
                CAST(ROUND(scroll_up) AS INTEGER),
                CAST(ROUND(scroll_down) AS INTEGER),
                CAST(ROUND(scroll_horizontal) AS INTEGER)
           FROM events
          WHERE id = (
                SELECT id FROM events
                 WHERE timestamp < ?1
                 ORDER BY timestamp DESC, id DESC
                 LIMIT 1
          )
         ORDER BY timestamp, id",
    )?;

    let rows = stmt.query_map(params![window_start, window_end], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, i64>(10)?,
            row.get::<_, i64>(11)?,
            row.get::<_, i64>(12)?,
            row.get::<_, i64>(13)? != 0,
            row.get::<_, Option<String>>(14)?,
            row.get::<_, i64>(15)?,
            row.get::<_, i64>(16)?,
            row.get::<_, i64>(17)?,
            row.get::<_, i64>(18)?,
            row.get::<_, i64>(19)?,
            row.get::<_, i64>(20)?,
            row.get::<_, i64>(21)?,
            row.get::<_, i64>(22)?,
        ))
    })?;

    let mut events = Vec::new();
    for row in rows {
        let (
            timestamp,
            app_id,
            title,
            category,
            active_ms,
            passive_ms,
            idle_ms,
            agent_ms,
            keystrokes,
            mouse_clicks,
            scroll_events,
            mouse_distance,
            jiggler_detected,
            project,
            backspace_count,
            modifier_count,
            left_clicks,
            right_clicks,
            middle_clicks,
            scroll_up,
            scroll_down,
            scroll_horizontal,
        ) = row?;
        let source_start_ms = parse_timestamp(&timestamp)?;
        let span_ms = active_ms
            .max(0)
            .saturating_add(passive_ms.max(0))
            .saturating_add(idle_ms.max(0));
        if span_ms > MAX_EVENT_SPAN_MS {
            tracing::warn!(
                timestamp = %timestamp,
                span_ms,
                "skipping event with an impossible duration"
            );
            continue;
        }
        let event = EventInterval {
            source_start_ms,
            start_ms: source_start_ms,
            app_id,
            title,
            category: Category::from_str(&category).unwrap_or(Category::Neutral),
            project,
            active_ms: active_ms.max(0),
            passive_ms: passive_ms.max(0),
            idle_ms: idle_ms.max(0),
            agent_ms: agent_ms.map(|value| value.max(0)),
            keystrokes: keystrokes.max(0),
            mouse_clicks: mouse_clicks.max(0),
            scroll_events: scroll_events.max(0),
            mouse_distance: mouse_distance.max(0),
            granular: GranularInput {
                backspace_count: backspace_count.max(0),
                modifier_count: modifier_count.max(0),
                left_clicks: left_clicks.max(0),
                right_clicks: right_clicks.max(0),
                middle_clicks: middle_clicks.max(0),
                scroll_up: scroll_up.max(0),
                scroll_down: scroll_down.max(0),
                scroll_horizontal: scroll_horizontal.max(0),
            },
            jiggler_detected,
        };
        if let Some(clipped) = event.clip(window_start_ms, window_end_ms) {
            events.push(clipped);
        }
    }
    Ok(events)
}

pub(super) fn load_human_intervals(
    conn: &Connection,
    config: &Config,
    window_start: &str,
    window_end: &str,
) -> Result<Vec<EventInterval>, Error> {
    let events = load_overlapping(conn, window_start, window_end)?;
    presence::apply(conn, config, events)
}

fn parse_timestamp(value: &str) -> Result<i64, Error> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.timestamp_millis())
        .map_err(|error| Error::NiriError(format!("invalid event timestamp {value:?}: {error}")))
}

#[cfg(test)]
mod tests;

/// Guards for durations that cannot come from a real focus session.
#[cfg(test)]
mod oversized_event_tests {
    use super::{MAX_EVENT_SPAN_MS, load_overlapping};
    use crate::config::Config;
    use crate::db::{init_db, run_migrations};

    #[test]
    fn impossible_event_durations_are_skipped_instead_of_expanded() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("database");
        init_db(&conn).expect("schema");
        run_migrations(&mut conn, &Config::default()).expect("migrations");
        conn.execute(
            "INSERT INTO events (timestamp, app_id, title, category, active_ms, idle_ms)
             VALUES ('2026-01-02T00:00:00+00:00', 'code', '', 'productive', 0, ?1)",
            [MAX_EVENT_SPAN_MS + 1],
        )
        .expect("malformed event");
        conn.execute(
            "INSERT INTO events (timestamp, app_id, title, category, active_ms, idle_ms)
             VALUES ('2026-01-02T01:00:00+00:00', 'code', '', 'productive', 60000, 0)",
            [],
        )
        .expect("measured event");

        let events = load_overlapping(
            &conn,
            "2026-01-02T00:00:00+00:00",
            "2026-01-03T00:00:00+00:00",
        )
        .expect("load");

        assert_eq!(events.len(), 1, "only the measured event survives");
        assert_eq!(events[0].total_ms(), 60_000);
    }
}
