//! Diagnostic events. A trigger keeps the newest ~10k rows, so this module only
//! appends and reads.

use sqlx::Row;

use toolhome_core::error::AppError;
use toolhome_core::models::{EventLevel, EventRecord, NewEvent, new_id, now};

use crate::servers::db_error;
use crate::{SqliteStore, parse_iso, time};

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct EventFilter {
    pub server_id: Option<String>,
    pub level: Option<EventLevel>,
    pub limit: i64,
}

impl SqliteStore {
    pub async fn append_event(&self, event: NewEvent) -> Result<EventRecord, AppError> {
        let record = EventRecord {
            id: new_id(),
            level: event.level,
            event_type: event.event_type,
            server_id: event.server_id,
            message: event.message,
            detail: event.detail,
            created_at: now(),
        };
        sqlx::query(
            "INSERT INTO events (id, level, type, server_id, message, detail_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(record.level.as_str())
        .bind(&record.event_type)
        .bind(&record.server_id)
        .bind(&record.message)
        .bind(serde_json::to_string(&record.detail).unwrap_or_else(|_| "{}".into()))
        .bind(time::to_iso(record.created_at))
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(record)
    }

    pub async fn list_events(&self, filter: EventFilter) -> Result<Vec<EventRecord>, AppError> {
        let limit = if filter.limit <= 0 {
            100
        } else {
            filter.limit.min(1_000)
        };
        let rows = sqlx::query(
            "SELECT * FROM events
             WHERE (?1 IS NULL OR server_id = ?1)
               AND (?2 IS NULL OR level = ?2)
             ORDER BY created_at DESC LIMIT ?3",
        )
        .bind(&filter.server_id)
        .bind(filter.level.map(|level| level.as_str()))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.iter().map(parse_event).collect()
    }
}

fn parse_event(row: &sqlx::sqlite::SqliteRow) -> Result<EventRecord, AppError> {
    let level: String = row.get("level");
    Ok(EventRecord {
        id: row.get("id"),
        level: EventLevel::parse(&level).unwrap_or(EventLevel::Info),
        event_type: row.get("type"),
        server_id: row.get("server_id"),
        message: row.get("message"),
        detail: serde_json::from_str(&row.get::<String, _>("detail_json"))
            .unwrap_or(serde_json::Value::Null),
        created_at: parse_iso(&row.get::<String, _>("created_at")),
    })
}
