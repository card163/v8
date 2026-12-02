//! 任务与执行记录的 SQLite 存储。

use anyhow::{Context, Result};
use ops_proto::{DayCount, Job, Run, RunFilter};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// 每个任务最多保留的已结束记录数
pub const MAX_RUNS_PER_JOB: u32 = 2000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    body TEXT NOT NULL,
    last_due INTEGER
);
CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id TEXT NOT NULL,
    job_name TEXT NOT NULL,
    cause TEXT NOT NULL,
    params TEXT NOT NULL,
    status TEXT NOT NULL,
    exit_code INTEGER,
    attempt INTEGER NOT NULL,
    queued_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    message TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS runs_job ON runs (job_id, id);
CREATE INDEX IF NOT EXISTS runs_status ON runs (status);
CREATE INDEX IF NOT EXISTS runs_queued ON runs (queued_at);
";

const RUN_COLUMNS: &str = "id, job_id, job_name, cause, params, status, exit_code, attempt, \
                           queued_at, started_at, finished_at, message";

/// 单元枚举存为变体名
fn tag(value: &impl Serialize) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

fn untag<T: DeserializeOwned>(row: &Row, index: usize) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    serde_json::from_value(serde_json::Value::String(text)).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn read_run(row: &Row) -> rusqlite::Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        job_id: row.get(1)?,
        job_name: row.get(2)?,
        trigger: untag(row, 3)?,
        params: row.get(4)?,
        status: untag(row, 5)?,
        exit_code: row.get(6)?,
        attempt: row.get(7)?,
        queued_at: row.get(8)?,
        started_at: row.get(9)?,
        finished_at: row.get(10)?,
        message: row.get(11)?,
    })
}

fn condition(filter: RunFilter) -> &'static str {
    match filter {
        RunFilter::All => "1",
        RunFilter::Active => "status IN ('Queued', 'Running')",
        RunFilter::Success => "status = 'Success'",
        RunFilter::Problem => "status IN ('Failed', 'Timeout', 'Lost')",
    }
}

pub struct Store {
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        // 脚本内容与 Webhook 地址可能含敏感信息，仅 root 可读
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let db = Connection::open(path).context("无法打开任务数据库")?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(Store { db })
    }

    /// 返回 (任务, 最近一次处理过的调度时间)，按创建顺序
    pub fn jobs(&self) -> Result<Vec<(Job, Option<i64>)>> {
        let mut query = self
            .db
            .prepare("SELECT body, last_due FROM jobs ORDER BY rowid")?;
        let rows = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(body, due)| Ok((serde_json::from_str(&body).context("任务数据损坏")?, due)))
            .collect()
    }

    pub fn save_job(&self, job: &Job, last_due: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO jobs (id, body, last_due) VALUES (?1, ?2, ?3) \
             ON CONFLICT(id) DO UPDATE SET body = ?2, last_due = ?3",
            params![job.id, serde_json::to_string(job)?, last_due],
        )?;
        Ok(())
    }

    pub fn set_last_due(&self, id: &str, due: i64) -> Result<()> {
        self.db.execute(
            "UPDATE jobs SET last_due = ?2 WHERE id = ?1",
            params![id, due],
        )?;
        Ok(())
    }

    pub fn delete_job(&self, id: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM runs WHERE job_id = ?1", [id])?;
        self.db.execute("DELETE FROM jobs WHERE id = ?1", [id])?;
        Ok(())
    }

    /// 写入新记录并返回编号（忽略传入的 `id`）
    pub fn insert_run(&self, run: &Run) -> Result<i64> {
        self.db.execute(
            "INSERT INTO runs (job_id, job_name, cause, params, status, exit_code, attempt, \
             queued_at, started_at, finished_at, message) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                run.job_id,
                run.job_name,
                tag(&run.trigger),
                run.params,
                tag(&run.status),
                run.exit_code,
                run.attempt,
                run.queued_at,
                run.started_at,
                run.finished_at,
                run.message
            ],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn update_run(&self, run: &Run) -> Result<()> {
        self.db.execute(
            "UPDATE runs SET status = ?2, exit_code = ?3, started_at = ?4, finished_at = ?5, \
             message = ?6 WHERE id = ?1",
            params![
                run.id,
                tag(&run.status),
                run.exit_code,
                run.started_at,
                run.finished_at,
                run.message
            ],
        )?;
        Ok(())
    }

    pub fn run(&self, id: i64) -> Result<Option<Run>> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM runs WHERE id = ?1");
        Ok(self.db.query_row(&sql, [id], read_run).optional()?)
    }

    /// 按时间倒序分页，返回 (记录, 总数)
    pub fn runs(
        &self,
        job_id: Option<&str>,
        filter: RunFilter,
        offset: u64,
        limit: u32,
    ) -> Result<(Vec<Run>, u64)> {
        let place = format!(
            "FROM runs WHERE (?1 IS NULL OR job_id = ?1) AND {}",
            condition(filter)
        );
        let total: i64 = self
            .db
            .query_row(&format!("SELECT COUNT(*) {place}"), [job_id], |r| r.get(0))?;
        let mut query = self.db.prepare(&format!(
            "SELECT {RUN_COLUMNS} {place} ORDER BY id DESC LIMIT ?2 OFFSET ?3"
        ))?;
        let runs = query
            .query_map(
                params![job_id, limit, offset.min(i64::MAX as u64) as i64],
                read_run,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((runs, total as u64))
    }

    pub fn last_run(&self, job_id: &str) -> Result<Option<Run>> {
        let sql =
            format!("SELECT {RUN_COLUMNS} FROM runs WHERE job_id = ?1 ORDER BY id DESC LIMIT 1");
        Ok(self.db.query_row(&sql, [job_id], read_run).optional()?)
    }

    /// 服务启动时，之前未结束的记录结果未知
    pub fn mark_unfinished_lost(&self, now: i64) -> Result<usize> {
        Ok(self.db.execute(
            "UPDATE runs SET status = 'Lost', finished_at = ?1, \
             message = '服务重启，执行结果未知' WHERE status IN ('Queued', 'Running')",
            [now],
        )?)
    }

    /// 删除结束时间早于 `before` 的记录，返回 (id, job_id)
    pub fn delete_before(&self, job_id: Option<&str>, before: i64) -> Result<Vec<(i64, String)>> {
        let mut query = self.db.prepare(
            "DELETE FROM runs WHERE (?1 IS NULL OR job_id = ?1) \
             AND status NOT IN ('Queued', 'Running') AND finished_at <= ?2 RETURNING id, job_id",
        )?;
        let removed = query
            .query_map(params![job_id, before], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(removed)
    }

    /// 每个任务只保留最近的若干条记录
    pub fn trim(&self, keep: u32) -> Result<Vec<(i64, String)>> {
        let mut query = self.db.prepare(
            "DELETE FROM runs WHERE id IN (SELECT id FROM (SELECT id, ROW_NUMBER() OVER \
             (PARTITION BY job_id ORDER BY id DESC) AS n FROM runs \
             WHERE status NOT IN ('Queued', 'Running')) WHERE n > ?1) RETURNING id, job_id",
        )?;
        let removed = query
            .query_map([keep], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(removed)
    }

    /// 最近 `days` 天（含今天）按本地日期统计
    pub fn daily(&self, days: u32) -> Result<Vec<DayCount>> {
        let mut query = self.db.prepare(
            "WITH RECURSIVE d(n, day) AS ( \
                 SELECT 0, date('now', 'localtime') \
                 UNION ALL SELECT n + 1, date(day, '-1 day') FROM d WHERE n + 1 < ?1 \
             ) \
             SELECT d.day, \
                    COALESCE(SUM(r.status = 'Success'), 0), \
                    COALESCE(SUM(r.status IN ('Failed', 'Timeout', 'Lost')), 0), \
                    COALESCE(SUM(r.status IN ('Killed', 'Discarded')), 0) \
             FROM d LEFT JOIN runs r ON date(r.queued_at, 'unixepoch', 'localtime') = d.day \
             GROUP BY d.day ORDER BY d.day",
        )?;
        let rows = query
            .query_map([days], |r| {
                Ok(DayCount {
                    date: r.get(0)?,
                    success: r.get::<_, i64>(1)? as u64,
                    failed: r.get::<_, i64>(2)? as u64,
                    other: r.get::<_, i64>(3)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}
