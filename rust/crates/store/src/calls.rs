//! Tool-call records and the aggregates the console reads.

use std::collections::BTreeMap;

use sqlx::Row;

use toolhome_core::error::AppError;
use toolhome_core::models::{
    EndpointType, FailingToolCount, PrincipalKind, ToolCallFilter, ToolCallRecord, ToolCallStats,
    ToolCallStatus, ToolCount,
};

use crate::servers::db_error;
use crate::{SqliteStore, parse_iso, time};

impl SqliteStore {
    pub async fn insert_tool_calls(&self, calls: &[ToolCallRecord]) -> Result<usize, AppError> {
        if calls.is_empty() {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        for call in calls {
            sqlx::query(
                "INSERT INTO tool_calls
                 (id, endpoint_type, principal_kind, principal_id, server_id, exposed_tool_name,
                  upstream_tool_name, status, error_type, started_at, completed_at, duration_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&call.id)
            .bind(call.endpoint_type.as_str())
            .bind(call.principal_kind.as_str())
            .bind(&call.principal_id)
            .bind(&call.server_id)
            .bind(&call.exposed_tool_name)
            .bind(&call.upstream_tool_name)
            .bind(call.status.as_str())
            .bind(&call.error_type)
            .bind(time::to_iso(call.started_at))
            .bind(time::to_iso(call.completed_at))
            .bind(call.duration_ms)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(calls.len())
    }

    pub async fn list_tool_calls(
        &self,
        filter: &ToolCallFilter,
    ) -> Result<Vec<ToolCallRecord>, AppError> {
        let limit = filter.limit.clamp(1, 500);
        let rows = sqlx::query(
            "SELECT * FROM tool_calls
             WHERE (?1 IS NULL OR server_id = ?1)
               AND (?2 IS NULL OR upstream_tool_name = ?2)
               AND (?3 IS NULL OR endpoint_type = ?3)
               AND (?4 IS NULL OR status = ?4)
               AND (?5 IS NULL OR started_at >= ?5)
               AND (?6 IS NULL OR started_at <= ?6)
             ORDER BY started_at DESC LIMIT ?7 OFFSET ?8",
        )
        .bind(&filter.server_id)
        .bind(&filter.tool)
        .bind(filter.endpoint_type.map(|value| value.as_str()))
        .bind(filter.status.map(|value| value.as_str()))
        .bind(filter.from.map(time::to_iso))
        .bind(filter.to.map(time::to_iso))
        .bind(limit)
        .bind(filter.offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.iter().map(parse_call).collect()
    }

    pub async fn count_tool_calls(&self, filter: &ToolCallFilter) -> Result<i64, AppError> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_calls
             WHERE (?1 IS NULL OR server_id = ?1)
               AND (?2 IS NULL OR upstream_tool_name = ?2)
               AND (?3 IS NULL OR endpoint_type = ?3)
               AND (?4 IS NULL OR status = ?4)",
        )
        .bind(&filter.server_id)
        .bind(&filter.tool)
        .bind(filter.endpoint_type.map(|value| value.as_str()))
        .bind(filter.status.map(|value| value.as_str()))
        .fetch_one(&self.pool)
        .await
        .map_err(db_error)
    }

    pub async fn tool_call_stats(
        &self,
        filter: &ToolCallFilter,
    ) -> Result<ToolCallStats, AppError> {
        let calls = self
            .list_tool_calls(&ToolCallFilter {
                limit: 500,
                offset: 0,
                ..filter.clone()
            })
            .await?;
        let mut by_status: BTreeMap<String, i64> = BTreeMap::new();
        let mut durations: Vec<i64> = Vec::with_capacity(calls.len());
        let mut tool_counts: BTreeMap<String, i64> = BTreeMap::new();
        let mut failing: BTreeMap<(String, Option<String>), i64> = BTreeMap::new();
        for call in &calls {
            *by_status
                .entry(call.status.as_str().to_string())
                .or_default() += 1;
            durations.push(call.duration_ms);
            *tool_counts
                .entry(call.upstream_tool_name.clone())
                .or_default() += 1;
            if call.status != ToolCallStatus::Success {
                *failing
                    .entry((call.upstream_tool_name.clone(), call.error_type.clone()))
                    .or_default() += 1;
            }
        }
        durations.sort_unstable();
        let total = calls.len() as i64;
        let success = calls
            .iter()
            .filter(|call| call.status == ToolCallStatus::Success)
            .count() as i64;
        let percentile = |p: f64| -> i64 {
            if durations.is_empty() {
                return 0;
            }
            let index = ((p / 100.0) * durations.len() as f64).ceil() as usize;
            durations[index.saturating_sub(1).min(durations.len() - 1)]
        };
        let mut top_tools: Vec<ToolCount> = tool_counts
            .into_iter()
            .map(|(tool, count)| ToolCount { tool, count })
            .collect();
        top_tools.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then(left.tool.cmp(&right.tool))
        });
        top_tools.truncate(10);
        let mut top_failing: Vec<FailingToolCount> = failing
            .into_iter()
            .map(|((tool, error_type), count)| FailingToolCount {
                tool,
                error_type,
                count,
            })
            .collect();
        top_failing.sort_by(|left, right| right.count.cmp(&left.count));
        top_failing.truncate(10);
        Ok(ToolCallStats {
            total,
            by_status,
            success,
            error: total - success,
            // One decimal, matching the TypeScript console's rate formatting.
            success_rate: if total == 0 {
                0.0
            } else {
                ((success as f64 / total as f64) * 1000.0).round() / 10.0
            },
            avg_duration_ms: if durations.is_empty() {
                0.0
            } else {
                durations.iter().sum::<i64>() as f64 / durations.len() as f64
            },
            p50_ms: percentile(50.0),
            p95_ms: percentile(95.0),
            top_tools,
            top_failing,
        })
    }

    pub async fn delete_old_tool_calls(
        &self,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, AppError> {
        let result = sqlx::query("DELETE FROM tool_calls WHERE started_at < ?")
            .bind(time::to_iso(before))
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(result.rows_affected())
    }
}

fn parse_call(row: &sqlx::sqlite::SqliteRow) -> Result<ToolCallRecord, AppError> {
    let endpoint: String = row.get("endpoint_type");
    let principal: String = row.get("principal_kind");
    let status: String = row.get("status");
    Ok(ToolCallRecord {
        id: row.get("id"),
        endpoint_type: match endpoint.as_str() {
            "aggregate" => EndpointType::Aggregate,
            "individual" => EndpointType::Individual,
            "management" => EndpointType::Management,
            _ => EndpointType::Cli,
        },
        principal_kind: match principal.as_str() {
            "control_key" => PrincipalKind::ControlKey,
            "oauth_client" => PrincipalKind::OAuthClient,
            "cli" => PrincipalKind::Cli,
            _ => PrincipalKind::AccessKey,
        },
        principal_id: row.get("principal_id"),
        server_id: row.get("server_id"),
        exposed_tool_name: row.get("exposed_tool_name"),
        upstream_tool_name: row.get("upstream_tool_name"),
        status: ToolCallStatus::parse(&status).unwrap_or(ToolCallStatus::ProtocolError),
        error_type: row.get("error_type"),
        started_at: parse_iso(&row.get::<String, _>("started_at")),
        completed_at: parse_iso(&row.get::<String, _>("completed_at")),
        duration_ms: row.get("duration_ms"),
    })
}
