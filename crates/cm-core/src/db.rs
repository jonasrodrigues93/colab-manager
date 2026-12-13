use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;
use crate::models::{
    DEFAULT_ALLOC_TIMEOUT_SECS, MeasureSource,
    DailyTemplateSpend, EventKind, EventRecord, GpuMeasurement, GpuRate, GpuTier, Lease, PodRecord,
    SessionRecord, SessionState, SetupPhase, SpendingLimits, Template, TemplateSpendSummary,
    UsageSample, rate_for,
};

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;
            ",
        )?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS pods (
                id TEXT PRIMARY KEY,
                template_id TEXT NOT NULL,
                preferred_gpu TEXT NOT NULL,
                local_port INTEGER NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pods_template
                ON pods(template_id);

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                pod_id TEXT NOT NULL DEFAULT '',
                template_id TEXT NOT NULL,
                colab_session_name TEXT NOT NULL,
                endpoint TEXT,
                gpu TEXT NOT NULL,
                state TEXT NOT NULL,
                current_phase TEXT,
                phase_started_at TEXT,
                started_at TEXT NOT NULL,
                ready_at TEXT,
                stopped_at TEXT,
                last_use_at TEXT NOT NULL,
                extended_until TEXT,
                spent_cu REAL NOT NULL DEFAULT 0.0,
                stop_reason TEXT,
                error_message TEXT,
                initiator TEXT NOT NULL DEFAULT 'you'
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_started
                ON sessions(started_at);

            CREATE TABLE IF NOT EXISTS setup_phases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                template_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                duration_secs INTEGER NOT NULL,
                recorded_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS usage_samples (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                sampled_at TEXT NOT NULL,
                balance_cu REAL NOT NULL,
                burn_rate_cu_h REAL NOT NULL,
                assignments_count INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_usage_sampled_at
                ON usage_samples(sampled_at);

            CREATE TABLE IF NOT EXISTS leases (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                pod_id TEXT NOT NULL DEFAULT '',
                template_id TEXT NOT NULL,
                owner TEXT NOT NULL,
                acquired_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_leases_session
                ON leases(session_id);

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                kind TEXT NOT NULL,
                template_id TEXT,
                title TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_events_ts
                ON events(ts DESC);

            CREATE TABLE IF NOT EXISTS gpu_measurements (
                gpu TEXT PRIMARY KEY,
                gpu_name TEXT NOT NULL,
                vram_mb INTEGER NOT NULL,
                ram_mb INTEGER NOT NULL,
                vcpus INTEGER NOT NULL,
                disk_gb INTEGER NOT NULL,
                measured_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS gpu_rates (
                gpu TEXT PRIMARY KEY,
                rate_cu_h REAL NOT NULL,
                measured_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                min_balance_cu REAL NOT NULL,
                daily_limit_cu REAL NOT NULL,
                monthly_limit_cu REAL NULL,
                month_start_day INTEGER NOT NULL DEFAULT 1,
                alloc_timeout_secs INTEGER NOT NULL DEFAULT 600,
                calibration_prompt_dismissed INTEGER NOT NULL DEFAULT 0
            );
            INSERT OR IGNORE INTO settings (id, min_balance_cu, daily_limit_cu)
            VALUES (1, 20.0, 15.0);

            -- Template secret values when CM_SECRETS_BACKEND=sqlite (no OS keyring).
            CREATE TABLE IF NOT EXISTS secret_values (
                service TEXT NOT NULL,
                name TEXT NOT NULL,
                value BLOB NOT NULL,
                PRIMARY KEY (service, name)
            );
            ",
        )?;

        {
            let mut stmt = conn.prepare("PRAGMA table_info(settings)")?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if !cols.iter().any(|c| c == "monthly_limit_cu") {
                conn.execute_batch("ALTER TABLE settings ADD COLUMN monthly_limit_cu REAL NULL;")?;
            }
            if !cols.iter().any(|c| c == "month_start_day") {
                conn.execute_batch(
                    "ALTER TABLE settings ADD COLUMN month_start_day INTEGER NOT NULL DEFAULT 1;",
                )?;
            }
            if !cols.iter().any(|c| c == "alloc_timeout_secs") {
                conn.execute_batch(
                    "ALTER TABLE settings ADD COLUMN alloc_timeout_secs INTEGER NOT NULL DEFAULT 600;",
                )?;
            }
            if !cols.iter().any(|c| c == "calibration_prompt_dismissed") {
                conn.execute_batch(
                    "ALTER TABLE settings ADD COLUMN calibration_prompt_dismissed INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
        }

        for table in ["gpu_measurements", "gpu_rates"] {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if !cols.iter().any(|c| c == "source") {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN source TEXT NOT NULL DEFAULT 'run';"
                ))?;
            }
        }

        for table in ["sessions", "setup_phases", "leases", "events"] {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if cols.iter().any(|c| c == "profile_id") {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} RENAME COLUMN profile_id TO template_id;"
                ))?;
            }
        }

        for table in ["sessions", "leases"] {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if !cols.iter().any(|c| c == "pod_id") {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN pod_id TEXT NOT NULL DEFAULT '';"
                ))?;
            }
        }

        conn.execute_batch(
            "
            UPDATE sessions SET pod_id = template_id WHERE pod_id = '';
            UPDATE leases SET pod_id = template_id WHERE pod_id = '';
            DROP INDEX IF EXISTS idx_sessions_profile_state;
            DROP INDEX IF EXISTS idx_setup_phases_profile;
            CREATE INDEX IF NOT EXISTS idx_sessions_template_state
                ON sessions(template_id, state);
            CREATE INDEX IF NOT EXISTS idx_sessions_pod_state
                ON sessions(pod_id, state);
            CREATE INDEX IF NOT EXISTS idx_setup_phases_template
                ON setup_phases(template_id, phase);
            ",
        )?;
        Ok(())
    }

    pub fn insert_pod(&self, pod: &PodRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO pods (id, template_id, preferred_gpu, local_port, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                pod.id,
                pod.template_id,
                pod.preferred_gpu.as_str(),
                pod.local_port.map(i64::from),
                pod.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn update_pod(&self, pod: &PodRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE pods SET preferred_gpu = ?2, local_port = ?3 WHERE id = ?1",
            params![
                pod.id,
                pod.preferred_gpu.as_str(),
                pod.local_port.map(i64::from),
            ],
        )?;
        Ok(())
    }

    pub fn get_pod(&self, id: &str) -> Result<Option<PodRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT p.id, p.template_id, p.preferred_gpu, p.local_port, p.created_at,
                    COALESCE((SELECT SUM(s.spent_cu) FROM sessions s WHERE s.pod_id = p.id), 0.0)
             FROM pods p
             WHERE p.id = ?1",
            params![id],
            map_pod_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_pods(&self) -> Result<Vec<PodRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.template_id, p.preferred_gpu, p.local_port, p.created_at,
                    COALESCE((SELECT SUM(s.spent_cu) FROM sessions s WHERE s.pod_id = p.id), 0.0)
             FROM pods p
             ORDER BY p.created_at ASC, p.id ASC",
        )?;
        let rows = stmt.query_map([], map_pod_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_pods_for_template(&self, template_id: &str) -> Result<Vec<PodRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.template_id, p.preferred_gpu, p.local_port, p.created_at,
                    COALESCE((SELECT SUM(s.spent_cu) FROM sessions s WHERE s.pod_id = p.id), 0.0)
             FROM pods p
             WHERE p.template_id = ?1
             ORDER BY p.created_at ASC, p.id ASC",
        )?;
        let rows = stmt.query_map(params![template_id], map_pod_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_pod(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute("DELETE FROM pods WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    pub fn insert_session(&self, s: &SessionRecord) -> Result<()> {
        let pod_id = if s.pod_id.is_empty() {
            s.template_id.as_str()
        } else {
            s.pod_id.as_str()
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (
                id, pod_id, template_id, colab_session_name, endpoint, gpu, state,
                current_phase, phase_started_at, started_at, ready_at, stopped_at,
                last_use_at, extended_until, spent_cu, stop_reason, error_message, initiator
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![
                s.id,
                pod_id,
                s.template_id,
                s.colab_session_name,
                s.endpoint,
                s.gpu.as_str(),
                s.state.as_str(),
                s.current_phase.map(|p| p.as_str()),
                s.phase_started_at.map(|t| t.to_rfc3339()),
                s.started_at.to_rfc3339(),
                s.ready_at.map(|t| t.to_rfc3339()),
                s.stopped_at.map(|t| t.to_rfc3339()),
                s.last_use_at.to_rfc3339(),
                s.extended_until.map(|t| t.to_rfc3339()),
                s.spent_cu,
                s.stop_reason,
                s.error_message,
                s.initiator,
            ],
        )?;
        Ok(())
    }

    pub fn update_session(&self, s: &SessionRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET
                endpoint = ?2,
                gpu = ?3,
                state = ?4,
                current_phase = ?5,
                phase_started_at = ?6,
                ready_at = ?7,
                stopped_at = ?8,
                last_use_at = ?9,
                extended_until = ?10,
                spent_cu = ?11,
                stop_reason = ?12,
                error_message = ?13
             WHERE id = ?1",
            params![
                s.id,
                s.endpoint,
                s.gpu.as_str(),
                s.state.as_str(),
                s.current_phase.map(|p| p.as_str()),
                s.phase_started_at.map(|t| t.to_rfc3339()),
                s.ready_at.map(|t| t.to_rfc3339()),
                s.stopped_at.map(|t| t.to_rfc3339()),
                s.last_use_at.to_rfc3339(),
                s.extended_until.map(|t| t.to_rfc3339()),
                s.spent_cu,
                s.stop_reason,
                s.error_message,
            ],
        )?;
        Ok(())
    }

    pub fn active_sessions(&self) -> Result<Vec<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, pod_id, template_id, colab_session_name, endpoint, gpu, state,
                    current_phase, phase_started_at, started_at, ready_at, stopped_at,
                    last_use_at, extended_until, spent_cu, stop_reason, error_message, initiator
             FROM sessions
             WHERE state IN ('creating','setup','ready','idle','stopping')
             ORDER BY started_at DESC",
        )?;
        let rows = stmt.query_map([], map_session_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn last_finished_session(&self, template_id: &str) -> Result<Option<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, pod_id, template_id, colab_session_name, endpoint, gpu, state,
                    current_phase, phase_started_at, started_at, ready_at, stopped_at,
                    last_use_at, extended_until, spent_cu, stop_reason, error_message, initiator
             FROM sessions
             WHERE template_id = ?1 AND state IN ('stopped','failed','lost')
             ORDER BY started_at DESC
             LIMIT 1",
            params![template_id],
            map_session_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn last_finished_session_for_pod(&self, pod_id: &str) -> Result<Option<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, pod_id, template_id, colab_session_name, endpoint, gpu, state,
                    current_phase, phase_started_at, started_at, ready_at, stopped_at,
                    last_use_at, extended_until, spent_cu, stop_reason, error_message, initiator
             FROM sessions
             WHERE pod_id = ?1 AND state IN ('stopped','failed','lost')
             ORDER BY started_at DESC
             LIMIT 1",
            params![pod_id],
            map_session_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn count_recent_lost_sessions(
        &self,
        template_id: &str,
        since: DateTime<Utc>,
    ) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sessions
             WHERE template_id = ?1
               AND state = 'lost'
               AND COALESCE(stopped_at, started_at) >= ?2",
            params![template_id, since.to_rfc3339()],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn count_recent_lost_sessions_for_pod(
        &self,
        pod_id: &str,
        since: DateTime<Utc>,
    ) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sessions
             WHERE pod_id = ?1
               AND state = 'lost'
               AND COALESCE(stopped_at, started_at) >= ?2",
            params![pod_id, since.to_rfc3339()],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn recent_sessions_for_template(
        &self,
        template_id: &str,
        limit: usize,
    ) -> Result<Vec<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, pod_id, template_id, colab_session_name, endpoint, gpu, state,
                    current_phase, phase_started_at, started_at, ready_at, stopped_at,
                    last_use_at, extended_until, spent_cu, stop_reason, error_message, initiator
             FROM sessions
             WHERE template_id = ?1 AND state IN ('stopped','failed','lost')
             ORDER BY started_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![template_id, limit as i64], map_session_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn average_startup_secs(&self) -> Result<Option<u64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT started_at, ready_at
             FROM sessions
             WHERE ready_at IS NOT NULL
             ORDER BY started_at DESC
             LIMIT 40",
        )?;
        let rows = stmt.query_map([], |row| {
            let s: String = row.get(0)?;
            let r: String = row.get(1)?;
            Ok((s, r))
        })?;
        let mut sum: i64 = 0;
        let mut count: i64 = 0;
        for row in rows {
            let (s, r) = row?;
            let dur = (parse_dt(&r) - parse_dt(&s)).num_seconds();
            if dur >= 0 {
                sum += dur;
                count += 1;
            }
        }
        if count == 0 {
            Ok(None)
        } else {
            Ok(Some((sum / count) as u64))
        }
    }

    pub fn record_setup_phase(
        &self,
        session_id: &str,
        template_id: &str,
        phase: SetupPhase,
        duration_secs: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO setup_phases (session_id, template_id, phase, duration_secs, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                template_id,
                phase.as_str(),
                duration_secs as i64,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn typical_phases_for_template(&self, template: &Template) -> Result<[u64; 4]> {
        let conn = self.conn.lock().unwrap();
        let mut out = template.typical_phases_secs;
        let mut stmt = conn.prepare(
            "SELECT phase, AVG(duration_secs)
             FROM (
                 SELECT phase, duration_secs
                 FROM setup_phases
                 WHERE template_id = ?1
                 ORDER BY id DESC
                 LIMIT 40
             )
             GROUP BY phase",
        )?;
        let rows = stmt.query_map(params![template.id], |row| {
            let phase: String = row.get(0)?;
            let avg: f64 = row.get(1)?;
            Ok((phase, avg))
        })?;
        for r in rows {
            let (phase_str, avg) = r?;
            if let Some(phase) = SetupPhase::parse(&phase_str) {
                out[phase.index()] = avg.round().max(1.0) as u64;
            }
        }
        Ok(out)
    }

    pub fn record_usage_sample(
        &self,
        balance_cu: f64,
        burn_rate_cu_h: f64,
        assignments_count: u32,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO usage_samples (sampled_at, balance_cu, burn_rate_cu_h, assignments_count)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                Utc::now().to_rfc3339(),
                balance_cu,
                burn_rate_cu_h,
                assignments_count as i64
            ],
        )?;
        Ok(())
    }

    /// Stores the hardware measured on a VM with this GPU.
    pub fn upsert_gpu_measurement(&self, m: &GpuMeasurement) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO gpu_measurements
               (gpu, gpu_name, vram_mb, ram_mb, vcpus, disk_gb, measured_at, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(gpu) DO UPDATE SET
               gpu_name = excluded.gpu_name, vram_mb = excluded.vram_mb,
               ram_mb = excluded.ram_mb, vcpus = excluded.vcpus,
               disk_gb = excluded.disk_gb, measured_at = excluded.measured_at,
               source = excluded.source",
            params![
                m.gpu.as_str(),
                m.gpu_name,
                m.vram_mb as i64,
                m.ram_mb as i64,
                m.vcpus as i64,
                m.disk_gb as i64,
                m.measured_at.to_rfc3339(),
                m.source.as_str()
            ],
        )?;
        Ok(())
    }

    pub fn gpu_measurements(&self) -> Result<Vec<GpuMeasurement>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT gpu, gpu_name, vram_mb, ram_mb, vcpus, disk_gb, measured_at, source
             FROM gpu_measurements",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (gpu, gpu_name, vram, ram, vcpus, disk, at, source) = row?;
            let (Some(gpu), Ok(at)) = (GpuTier::parse(&gpu), DateTime::parse_from_rfc3339(&at))
            else {
                continue;
            };
            out.push(GpuMeasurement {
                gpu,
                gpu_name,
                vram_mb: vram.max(0) as u64,
                ram_mb: ram.max(0) as u64,
                vcpus: vcpus.max(0) as u32,
                disk_gb: disk.max(0) as u64,
                measured_at: at.with_timezone(&Utc),
                source: MeasureSource::parse(&source),
            });
        }
        Ok(out)
    }

    /// Records Colab's hourly rate for a GPU.
    pub fn upsert_gpu_rate(
        &self,
        gpu: GpuTier,
        rate_cu_h: f64,
        source: MeasureSource,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO gpu_rates (gpu, rate_cu_h, measured_at, source) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(gpu) DO UPDATE SET
               rate_cu_h = excluded.rate_cu_h, measured_at = excluded.measured_at,
               source = excluded.source",
            params![gpu.as_str(), rate_cu_h, Utc::now().to_rfc3339(), source.as_str()],
        )?;
        Ok(())
    }

    pub fn gpu_rates(&self) -> Result<Vec<GpuRate>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT gpu, rate_cu_h, measured_at, source FROM gpu_rates")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (gpu, rate_cu_h, at, source) = row?;
            let (Some(gpu), Ok(at)) = (GpuTier::parse(&gpu), DateTime::parse_from_rfc3339(&at))
            else {
                continue;
            };
            out.push(GpuRate {
                gpu,
                rate_cu_h,
                measured_at: at.with_timezone(&Utc),
                source: MeasureSource::parse(&source),
            });
        }
        Ok(out)
    }

    pub fn latest_usage_sample(&self) -> Result<Option<UsageSample>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, sampled_at, balance_cu, burn_rate_cu_h, assignments_count
             FROM usage_samples
             ORDER BY id DESC
             LIMIT 1",
            [],
            |row| {
                let ts: String = row.get(1)?;
                Ok(UsageSample {
                    id: row.get(0)?,
                    sampled_at: parse_dt(&ts),
                    balance_cu: row.get(2)?,
                    burn_rate_cu_h: row.get(3)?,
                    assignments_count: row.get::<_, i64>(4)?.max(0) as u32,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn recent_usage_samples(&self, days: i64) -> Result<Vec<UsageSample>> {
        let cutoff = (Utc::now() - Duration::days(days)).to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, sampled_at, balance_cu, burn_rate_cu_h, assignments_count
             FROM usage_samples
             WHERE sampled_at >= ?1
             ORDER BY sampled_at ASC",
        )?;
        let rows = stmt.query_map(params![cutoff], |row| {
            let ts: String = row.get(1)?;
            Ok(UsageSample {
                id: row.get(0)?,
                sampled_at: parse_dt(&ts),
                balance_cu: row.get(2)?,
                burn_rate_cu_h: row.get(3)?,
                assignments_count: row.get::<_, i64>(4)?.max(0) as u32,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn acquire_lease(&self, lease: &Lease) -> Result<()> {
        let pod_id = if lease.pod_id.is_empty() {
            lease.template_id.as_str()
        } else {
            lease.pod_id.as_str()
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO leases (id, session_id, pod_id, template_id, owner, acquired_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                lease.id,
                lease.session_id,
                pod_id,
                lease.template_id,
                lease.owner,
                lease.acquired_at.to_rfc3339(),
                lease.expires_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn release_lease(&self, lease_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let affected = conn.execute("DELETE FROM leases WHERE id = ?1", params![lease_id])?;
        Ok(affected > 0)
    }

    pub fn renew_lease(&self, lease_id: &str, expires_at: DateTime<Utc>) -> Result<Option<Lease>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM leases WHERE expires_at <= ?1", params![now])?;
        let affected = conn.execute(
            "UPDATE leases SET expires_at = ?2 WHERE id = ?1",
            params![lease_id, expires_at.to_rfc3339()],
        )?;
        if affected == 0 {
            return Ok(None);
        }
        conn.query_row(
            "SELECT id, session_id, pod_id, template_id, owner, acquired_at, expires_at
             FROM leases
             WHERE id = ?1",
            params![lease_id],
            map_lease_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn release_session_leases(&self, session_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM leases WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    pub fn active_leases(&self) -> Result<Vec<Lease>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM leases WHERE expires_at <= ?1", params![now])?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, pod_id, template_id, owner, acquired_at, expires_at
             FROM leases
             ORDER BY acquired_at ASC",
        )?;
        let rows = stmt.query_map([], map_lease_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_event(
        &self,
        kind: EventKind,
        template_id: Option<&str>,
        title: &str,
        detail: &str,
    ) -> Result<()> {
        // Event text is shown in the UI and API: never store credentials.
        let title = &crate::secrets::redact_credentials(title);
        let detail = &crate::secrets::redact_credentials(detail);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO events (ts, kind, template_id, title, detail)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Utc::now().to_rfc3339(),
                kind.as_str(),
                template_id,
                title,
                detail,
            ],
        )?;
        Ok(())
    }

    pub fn recent_events(&self, limit: usize) -> Result<Vec<EventRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, ts, kind, template_id, title, detail
             FROM events
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let ts: String = row.get(1)?;
            let kind_s: String = row.get(2)?;
            Ok(EventRecord {
                id: row.get(0)?,
                ts: parse_dt(&ts),
                kind: EventKind::parse(&kind_s),
                template_id: row.get(3)?,
                title: row.get(4)?,
                detail: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn spending_limits(&self) -> Result<SpendingLimits> {
        let conn = self.conn.lock().unwrap();
        let limits = conn
            .query_row(
                "SELECT min_balance_cu, daily_limit_cu, monthly_limit_cu, month_start_day FROM settings WHERE id = 1",
                [],
                |row| {
                    let day: i64 = row.get(3)?;
                    Ok(SpendingLimits {
                        min_balance_cu: row.get(0)?,
                        daily_limit_cu: row.get(1)?,
                        monthly_limit_cu: row.get(2)?,
                        month_start_day: day.clamp(1, 28) as u8,
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        Ok(limits)
    }

    pub fn set_spending_limits(&self, limits: SpendingLimits) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (id, min_balance_cu, daily_limit_cu, monthly_limit_cu, month_start_day)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               min_balance_cu = excluded.min_balance_cu,
               daily_limit_cu = excluded.daily_limit_cu,
               monthly_limit_cu = excluded.monthly_limit_cu,
               month_start_day = excluded.month_start_day",
            params![
                limits.min_balance_cu,
                limits.daily_limit_cu,
                limits.monthly_limit_cu,
                i64::from(limits.month_start_day),
            ],
        )?;
        Ok(())
    }

    /// How long `colab new` may wait for Colab to allocate a VM.
    pub fn alloc_timeout_secs(&self) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let secs: Option<i64> = conn
            .query_row(
                "SELECT alloc_timeout_secs FROM settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(secs
            .and_then(|s| u64::try_from(s).ok())
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_ALLOC_TIMEOUT_SECS))
    }

    pub fn set_alloc_timeout_secs(&self, secs: u64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE settings SET alloc_timeout_secs = ?1 WHERE id = 1",
            params![secs as i64],
        )?;
        Ok(())
    }

    pub fn calibration_prompt_dismissed(&self) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let v: Option<i64> = conn
            .query_row(
                "SELECT calibration_prompt_dismissed FROM settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(v.unwrap_or(0) != 0)
    }

    pub fn set_calibration_prompt_dismissed(&self, dismissed: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE settings SET calibration_prompt_dismissed = ?1 WHERE id = 1",
            params![i64::from(dismissed)],
        )?;
        Ok(())
    }

    /// Stored secret value (SQLite secrets backend).
    pub fn secret_value(&self, service: &str, name: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT value FROM secret_values WHERE service = ?1 AND name = ?2",
                params![service, name],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?)
    }

    pub fn set_secret_value(&self, service: &str, name: &str, value: &[u8]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO secret_values (service, name, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(service, name) DO UPDATE SET value = excluded.value",
            params![service, name, value],
        )?;
        Ok(())
    }

    /// Returns whether a value was deleted.
    pub fn delete_secret_value(&self, service: &str, name: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM secret_values WHERE service = ?1 AND name = ?2",
            params![service, name],
        )?;
        Ok(n > 0)
    }

    pub fn spend_today_cu(&self) -> Result<f64> {
        let today_prefix = Utc::now().format("%Y-%m-%d").to_string();
        let conn = self.conn.lock().unwrap();
        let total: f64 = conn.query_row(
            "SELECT COALESCE(SUM(spent_cu), 0.0)
             FROM sessions
             WHERE substr(started_at, 1, 10) = ?1",
            params![today_prefix],
            |row| row.get(0),
        )?;
        Ok(total)
    }

    pub fn spend_between_cu(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<f64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT started_at, spent_cu FROM sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        let mut total = 0.0;
        for r in rows {
            let (started_s, spent) = r?;
            if let Ok(dt) = DateTime::parse_from_rfc3339(&started_s) {
                let utc = dt.with_timezone(&Utc);
                if utc >= start && utc < end {
                    total += spent;
                }
            }
        }
        Ok(total)
    }

    pub fn daily_spend_last_30_days(&self) -> Result<Vec<DailyTemplateSpend>> {
        let cutoff = (Utc::now() - Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT substr(started_at, 1, 10) AS day, template_id, COALESCE(SUM(spent_cu), 0.0)
             FROM sessions
             WHERE substr(started_at, 1, 10) >= ?1
             GROUP BY day, template_id
             ORDER BY day ASC",
        )?;
        let rows = stmt.query_map(params![cutoff], |row| {
            Ok(DailyTemplateSpend {
                day: row.get(0)?,
                template_id: row.get(1)?,
                spent_cu: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn month_spend_by_template(
        &self,
        templates: &[Template],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<TemplateSpendSummary>> {
        let rates = self.gpu_rates()?;
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT template_id, started_at, spent_cu FROM sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })?;
        let mut map: HashMap<String, (u64, f64)> = HashMap::new();
        for r in rows {
            let (id, started_s, spent) = r?;
            if let Ok(dt) = DateTime::parse_from_rfc3339(&started_s) {
                let utc = dt.with_timezone(&Utc);
                if utc >= start && utc < end {
                    let entry = map.entry(id).or_insert((0, 0.0));
                    entry.0 += 1;
                    entry.1 += spent;
                }
            }
        }
        let mut out: Vec<TemplateSpendSummary> = templates
            .iter()
            .map(|t| {
                let (sessions_count, spent_cu) = map.get(&t.id).copied().unwrap_or((0, 0.0));
                TemplateSpendSummary {
                    template_id: t.id.clone(),
                    template_name: t.name.clone(),
                    tint: t.tint.clone(),
                    sessions_count,
                    spent_cu,
                    rate_cu_h: rate_for(&rates, t.primary_hardware()),
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.spent_cu
                .partial_cmp(&a.spent_cu)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(out)
    }
}

fn map_pod_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PodRecord> {
    let gpu_s: String = row.get(2)?;
    let port_i: Option<i64> = row.get(3)?;
    let created: String = row.get(4)?;
    Ok(PodRecord {
        id: row.get(0)?,
        template_id: row.get(1)?,
        preferred_gpu: GpuTier::parse(&gpu_s).unwrap_or(GpuTier::Cpu),
        local_port: port_i.and_then(|p| u16::try_from(p).ok()),
        created_at: parse_dt(&created),
        total_spent_cu: row.get(5)?,
    })
}

fn map_lease_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Lease> {
    let pod_id_raw: String = row.get(2)?;
    let template_id: String = row.get(3)?;
    let pod_id = if pod_id_raw.is_empty() {
        template_id.clone()
    } else {
        pod_id_raw
    };
    let acq: String = row.get(5)?;
    let exp: String = row.get(6)?;
    Ok(Lease {
        id: row.get(0)?,
        session_id: row.get(1)?,
        pod_id,
        template_id,
        owner: row.get(4)?,
        acquired_at: parse_dt(&acq),
        expires_at: parse_dt(&exp),
    })
}

fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let pod_id_raw: String = row.get(1)?;
    let template_id: String = row.get(2)?;
    let pod_id = if pod_id_raw.is_empty() {
        template_id.clone()
    } else {
        pod_id_raw
    };
    let gpu_s: String = row.get(5)?;
    let state_s: String = row.get(6)?;
    let phase_s: Option<String> = row.get(7)?;
    let phase_started: Option<String> = row.get(8)?;
    let started: String = row.get(9)?;
    let ready: Option<String> = row.get(10)?;
    let stopped: Option<String> = row.get(11)?;
    let last_use: String = row.get(12)?;
    let extended: Option<String> = row.get(13)?;

    Ok(SessionRecord {
        id: row.get(0)?,
        pod_id,
        template_id,
        colab_session_name: row.get(3)?,
        endpoint: row.get(4)?,
        gpu: GpuTier::parse(&gpu_s).unwrap_or(GpuTier::Cpu),
        state: SessionState::parse(&state_s),
        current_phase: phase_s.as_deref().and_then(SetupPhase::parse),
        phase_started_at: phase_started.as_deref().map(parse_dt),
        started_at: parse_dt(&started),
        ready_at: ready.as_deref().map(parse_dt),
        stopped_at: stopped.as_deref().map(parse_dt),
        last_use_at: parse_dt(&last_use),
        extended_until: extended.as_deref().map(parse_dt),
        spent_cu: row.get(14)?,
        stop_reason: row.get(15)?,
        error_message: row.get(16)?,
        initiator: row.get(17)?,
    })
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_session_and_limits() {
        let db = Database::open_in_memory().unwrap();
        let limits = SpendingLimits {
            min_balance_cu: 25.0,
            daily_limit_cu: 18.0,
            monthly_limit_cu: Some(120.0),
            month_start_day: 15,
        };
        db.set_spending_limits(limits).unwrap();
        let loaded = db.spending_limits().unwrap();
        assert_eq!(loaded.min_balance_cu, 25.0);
        assert_eq!(loaded.daily_limit_cu, 18.0);
        assert_eq!(loaded.monthly_limit_cu, Some(120.0));
        assert_eq!(loaded.month_start_day, 15);
    }

    #[test]
    fn migrates_settings_table_monthly_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                min_balance_cu REAL NOT NULL,
                daily_limit_cu REAL NOT NULL
            );
            INSERT INTO settings (id, min_balance_cu, daily_limit_cu) VALUES (1, 30.0, 12.0);
            ",
        )
        .unwrap();

        let db = Database {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate().unwrap();

        let loaded = db.spending_limits().unwrap();
        assert_eq!(loaded.min_balance_cu, 30.0);
        assert_eq!(loaded.daily_limit_cu, 12.0);
        assert_eq!(loaded.monthly_limit_cu, None);
        assert_eq!(loaded.month_start_day, 1);
    }

    #[test]
    fn migrates_legacy_profile_id_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                profile_id TEXT NOT NULL,
                colab_session_name TEXT NOT NULL,
                endpoint TEXT,
                gpu TEXT NOT NULL,
                state TEXT NOT NULL,
                current_phase TEXT,
                phase_started_at TEXT,
                started_at TEXT NOT NULL,
                ready_at TEXT,
                stopped_at TEXT,
                last_use_at TEXT NOT NULL,
                extended_until TEXT,
                spent_cu REAL NOT NULL DEFAULT 0.0,
                stop_reason TEXT,
                error_message TEXT,
                initiator TEXT NOT NULL DEFAULT 'you'
            );
            CREATE INDEX idx_sessions_profile_state ON sessions(profile_id, state);
            CREATE TABLE setup_phases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                duration_secs INTEGER NOT NULL,
                recorded_at TEXT NOT NULL
            );
            CREATE INDEX idx_setup_phases_profile ON setup_phases(profile_id, phase);
            CREATE TABLE leases (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                owner TEXT NOT NULL,
                acquired_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                kind TEXT NOT NULL,
                profile_id TEXT,
                title TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO sessions (
                id, profile_id, colab_session_name, gpu, state, started_at, last_use_at
            ) VALUES ('s1', 'workbench', 'cm-workbench', 'cpu', 'ready', '2026-12-12T00:00:00Z', '2026-12-12T00:00:00Z');
            ",
        )
        .unwrap();

        let db = Database {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate().unwrap();

        let active = db.active_sessions().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].template_id, "workbench");
    }

    #[test]
    fn renews_active_lease_and_rejects_expired_or_missing() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.renew_lease("missing", Utc::now()).unwrap().is_none());

        let now = Utc::now();
        let lease = Lease {
            id: "l-active".to_owned(),
            session_id: "s1".to_owned(),
            pod_id: "chat-brain".to_owned(),
            template_id: "chat-brain".to_owned(),
            owner: "attach:1".to_owned(),
            acquired_at: now,
            expires_at: now + chrono::Duration::seconds(60),
        };
        db.acquire_lease(&lease).unwrap();
        let new_exp = now + chrono::Duration::seconds(300);
        let renewed = db
            .renew_lease("l-active", new_exp)
            .unwrap()
            .expect("active lease should renew");
        assert!(renewed.expires_at > lease.expires_at);

        let expired_lease = Lease {
            id: "l-expired".to_owned(),
            session_id: "s1".to_owned(),
            pod_id: "chat-brain".to_owned(),
            template_id: "chat-brain".to_owned(),
            owner: "attach:2".to_owned(),
            acquired_at: now - chrono::Duration::seconds(120),
            expires_at: now - chrono::Duration::seconds(5),
        };
        db.acquire_lease(&expired_lease).unwrap();
        assert!(
            db.renew_lease("l-expired", new_exp).unwrap().is_none(),
            "expired lease must return None"
        );
    }

    #[test]
    fn gpu_measurements_and_rates_upsert() {
        let db = Database::open_in_memory().unwrap();
        let mut m = GpuMeasurement {
            gpu: GpuTier::L4,
            gpu_name: "NVIDIA L4".into(),
            vram_mb: 23034,
            ram_mb: 54234,
            vcpus: 12,
            disk_gb: 236,
            measured_at: Utc::now(),
            source: MeasureSource::Run,
        };
        db.upsert_gpu_measurement(&m).unwrap();
        m.vcpus = 8;
        db.upsert_gpu_measurement(&m).unwrap();
        let all = db.gpu_measurements().unwrap();
        assert_eq!((all.len(), all[0].vcpus), (1, 8));

        assert!(db.gpu_rates().unwrap().is_empty());
        db.upsert_gpu_rate(GpuTier::G4, 2.5, MeasureSource::Run).unwrap();
        db.upsert_gpu_rate(GpuTier::G4, 2.73, MeasureSource::Calibration).unwrap();
        let rates = db.gpu_rates().unwrap();
        assert_eq!(rate_for(&rates, GpuTier::G4), Some(2.73));
        assert_eq!(rate_for(&rates, GpuTier::L4), None);
    }
}
