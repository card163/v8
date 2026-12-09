//! 单机任务调度器：定时触发、阻塞策略、重试、子任务、告警与执行记录。

mod alert;
mod migrate;
mod runner;
mod schedule;
mod store;
mod validate;

use crate::config::Paths;
use crate::util;
use anyhow::{bail, Context, Result};
use ops_proto::{
    Job, JobList, JobView, LogChunk, Report, Response, Run, RunFilter, RunPage, RunStatus,
    Schedule, Trigger,
};
use schedule::Compiled;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;
use store::Store;
use tokio::sync::oneshot;

const TICK: Duration = Duration::from_millis(250);
/// 超过这么久才处理到的触发视为错过
const MISFIRE_GRACE: i64 = 5;
const MAX_QUEUE: usize = 100;
const PRUNE_EVERY: i64 = 3600;
const LOG_CHUNK: u64 = 256 * 1024;
const LOG_WINDOW: u64 = 1024 * 1024;

struct Entry {
    job: Job,
    schedule: Compiled,
    next: Option<i64>,
}

/// 每个任务同一时间最多执行一个实例（并发模式除外）
#[derive(Default)]
struct Active {
    running: Vec<(i64, Option<oneshot::Sender<&'static str>>)>,
    queue: VecDeque<i64>,
}

struct Inner {
    store: Store,
    /// 按创建顺序
    order: Vec<String>,
    jobs: HashMap<String, Entry>,
    active: HashMap<String, Active>,
}

/// 系统用户的 uid
pub fn user_id(name: &str) -> anyhow::Result<u32> {
    runner::lookup_user(name).map(|a| a.uid)
}

pub struct Scheduler {
    inner: Mutex<Inner>,
    me: Weak<Scheduler>,
    log_dir: PathBuf,
    work_dir: PathBuf,
    paths: Paths,
    retention_days: u32,
    hostname: String,
}

fn entry(job: Job, now: i64) -> Entry {
    // 无法解析的调度（例如数据被手工改坏）按手动任务处理
    let schedule = schedule::compile(&job.schedule).unwrap_or(Compiled::Manual);
    let next = job.enabled.then(|| schedule.next_after(now)).flatten();
    Entry {
        job,
        schedule,
        next,
    }
}

impl Scheduler {
    pub fn start(paths: &Paths, retention_days: u32) -> Result<Arc<Scheduler>> {
        let work_dir = paths.data_dir.join("jobs");
        let log_dir = paths.log_dir.join("jobs");
        // 清理上次异常退出遗留的脚本
        let _ = fs::remove_dir_all(&work_dir);
        util::ensure_dir(&work_dir, 0o711)?;
        util::ensure_dir(&log_dir, 0o700)?;
        let store = Store::open(&paths.data_dir.join("jobs.db"))?;
        let now = util::unix_now();
        migrate::legacy_cron(paths, &store, now)?;
        store.mark_unfinished_lost(now)?;

        let mut inner = Inner {
            store,
            order: Vec::new(),
            jobs: HashMap::new(),
            active: HashMap::new(),
        };
        let mut missed = Vec::new();
        for (job, last_due) in inner.store.jobs()? {
            let id = job.id.clone();
            let e = entry(job, now);
            // 停机期间是否错过了触发
            let overdue = last_due
                .and_then(|due| e.schedule.next_after(due))
                .is_some_and(|t| t < now - MISFIRE_GRACE);
            if e.job.enabled && overdue && e.job.misfire == ops_proto::Misfire::FireOnce {
                missed.push(id.clone());
            }
            inner.order.push(id.clone());
            inner.jobs.insert(id, e);
        }
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap_or_default()
            .trim()
            .to_string();
        let scheduler = Arc::new_cyclic(|me| Scheduler {
            inner: Mutex::new(inner),
            me: me.clone(),
            log_dir,
            work_dir,
            paths: paths.clone(),
            retention_days,
            hostname,
        });
        {
            let mut inner = scheduler.lock();
            for id in missed {
                scheduler.trigger(&mut inner, &id, Trigger::Misfire, None, 1)?;
                inner.store.set_last_due(&id, now)?;
            }
        }
        tokio::spawn(tick_loop(Arc::downgrade(&scheduler)));
        Ok(scheduler)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // 持锁代码发生 panic 后仍应继续调度
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log_path(&self, job_id: &str, run_id: i64) -> PathBuf {
        self.log_dir.join(job_id).join(format!("{run_id}.log"))
    }

    fn remove_logs(&self, removed: &[(i64, String)]) {
        for (id, job) in removed {
            let _ = fs::remove_file(self.log_path(job, *id));
        }
    }

    fn fire_due(&self, now: i64) {
        let mut inner = self.lock();
        let due: Vec<(String, i64)> = inner
            .order
            .iter()
            .filter_map(|id| {
                let next = inner.jobs.get(id)?.next?;
                (next <= now).then(|| (id.clone(), next))
            })
            .collect();
        for (id, at) in due {
            let Some(e) = inner.jobs.get_mut(&id) else {
                continue;
            };
            e.next = e.schedule.next_after(now);
            let late = now - at > MISFIRE_GRACE;
            let cause = match (late, e.job.misfire) {
                (false, _) => Some(Trigger::Schedule),
                (true, ops_proto::Misfire::FireOnce) => Some(Trigger::Misfire),
                (true, ops_proto::Misfire::Skip) => None,
            };
            if let Err(err) = inner.store.set_last_due(&id, now) {
                tracing::warn!("记录调度时间失败: {err:#}");
            }
            if let Some(cause) = cause {
                if let Err(err) = self.trigger(&mut inner, &id, cause, None, 1) {
                    tracing::error!("触发任务 {id} 失败: {err:#}");
                }
            }
        }
    }

    /// 系统时间被回拨后重新计算，否则任务会长时间不触发
    fn reschedule_all(&self, now: i64) {
        for e in self.lock().jobs.values_mut() {
            e.next = e.job.enabled.then(|| e.schedule.next_after(now)).flatten();
        }
    }

    fn prune(&self, now: i64) {
        let removed = {
            let inner = self.lock();
            let before = now - i64::from(self.retention_days.max(1)) * 86400;
            let old = inner.store.delete_before(None, before);
            let extra = inner.store.trim(store::MAX_RUNS_PER_JOB);
            match (old, extra) {
                (Ok(mut a), Ok(b)) => {
                    a.extend(b);
                    a
                }
                (a, b) => {
                    tracing::warn!("清理执行记录失败: {:?} {:?}", a.err(), b.err());
                    return;
                }
            }
        };
        self.remove_logs(&removed);
    }

    /// 创建一条执行记录，并按阻塞策略决定立即执行、排队或丢弃
    fn trigger(
        &self,
        inner: &mut Inner,
        job_id: &str,
        cause: Trigger,
        params: Option<String>,
        attempt: u32,
    ) -> Result<i64> {
        use ops_proto::Blocking;
        let job = &inner.jobs.get(job_id).context("任务不存在")?.job;
        let blocking = job.blocking;
        let now = util::unix_now();
        let mut run = Run {
            id: 0,
            job_id: job.id.clone(),
            job_name: job.name.clone(),
            trigger: cause,
            params: params.unwrap_or_else(|| job.params.clone()),
            status: RunStatus::Queued,
            exit_code: None,
            attempt,
            queued_at: now,
            started_at: None,
            finished_at: None,
            message: String::new(),
        };
        let active = inner.active.entry(job_id.to_string()).or_default();
        let busy = !active.running.is_empty();
        let discard = match blocking {
            Blocking::DiscardLater if busy => Some("上一次执行尚未结束"),
            Blocking::Serial if active.queue.len() >= MAX_QUEUE => Some("排队数量已达上限"),
            Blocking::Parallel if active.running.len() >= usize::from(job.max_parallel.max(1)) => {
                Some("并发数量已达上限")
            }
            _ => None,
        };
        if let Some(reason) = discard {
            run.status = RunStatus::Discarded;
            run.finished_at = Some(now);
            run.message = reason.into();
        }
        run.id = inner.store.insert_run(&run)?;
        if discard.is_some() {
            return Ok(run.id);
        }
        if !busy || blocking == Blocking::Parallel {
            self.launch(inner, run.id)?;
            return Ok(run.id);
        }
        if blocking == Blocking::CoverEarlier {
            let replaced: Vec<i64> = active.queue.drain(..).collect();
            for cancel in active.running.iter_mut().filter_map(|r| r.1.take()) {
                let _ = cancel.send("被后续触发覆盖");
            }
            active.queue.push_back(run.id);
            for id in replaced {
                end_queued(&inner.store, id, "被后续触发覆盖")?;
            }
        } else {
            active.queue.push_back(run.id);
        }
        Ok(run.id)
    }

    fn launch(&self, inner: &mut Inner, run_id: i64) -> Result<()> {
        let mut run = inner.store.run(run_id)?.context("执行记录不存在")?;
        let job = inner
            .jobs
            .get(&run.job_id)
            .context("任务不存在")?
            .job
            .clone();
        run.status = RunStatus::Running;
        run.started_at = Some(util::unix_now());
        inner.store.update_run(&run)?;
        let (cancel, cancelled) = oneshot::channel();
        inner
            .active
            .entry(job.id.clone())
            .or_default()
            .running
            .push((run_id, Some(cancel)));
        let me = self.me.upgrade().context("调度器已停止")?;
        tokio::spawn(async move {
            let log = me.log_path(&job.id, run.id);
            // 每次执行时读取备份目录设置
            let outcome = match super::settings::backup_dir(&me.paths) {
                Ok(dir) => {
                    let backup = runner::BackupEnv {
                        dir,
                        defaults_file: me.paths.mysql_defaults_file.clone(),
                    };
                    runner::execute(&job, &run, &log, &me.work_dir, &backup, cancelled).await
                }
                Err(e) => runner::Outcome::failed(&log, format!("{e:#}")),
            };
            run.status = outcome.status;
            run.exit_code = outcome.exit_code;
            run.message = outcome.message;
            run.finished_at = Some(util::unix_now());
            me.finished(run);
        });
        Ok(())
    }

    fn finished(&self, run: Run) {
        let mut inner = self.lock();
        if let Err(e) = inner.store.update_run(&run) {
            tracing::error!("保存执行结果失败: {e:#}");
        }
        if let Some(a) = inner.active.get_mut(&run.job_id) {
            a.running.retain(|r| r.0 != run.id);
        }
        let Some(job) = inner.jobs.get(&run.job_id).map(|e| e.job.clone()) else {
            return;
        };
        match run.status {
            RunStatus::Success => {
                if job.notify_success {
                    self.notify(&job, &run);
                }
                for child in &job.children {
                    if inner.jobs.contains_key(child) {
                        if let Err(e) = self.trigger(&mut inner, child, Trigger::Parent, None, 1) {
                            tracing::error!("触发子任务 {child} 失败: {e:#}");
                        }
                    }
                }
            }
            RunStatus::Failed | RunStatus::Timeout => self.after_failure(&job, &run),
            _ => {}
        }
        // 启动下一个排队的实例
        while let Some(a) = inner.active.get_mut(&run.job_id) {
            if !a.running.is_empty() {
                break;
            }
            let Some(next) = a.queue.pop_front() else {
                break;
            };
            if let Err(e) = self.launch(&mut inner, next) {
                tracing::error!("启动排队任务失败: {e:#}");
            }
        }
    }

    /// 还有重试机会则稍后重试，否则发送告警
    fn after_failure(&self, job: &Job, run: &Run) {
        let Some(me) = self.me.upgrade() else {
            return;
        };
        let (job, run) = (job.clone(), run.clone());
        if run.attempt <= u32::from(job.retries) {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(job.retry_interval_secs.max(1))).await;
                let mut inner = me.lock();
                if inner.jobs.contains_key(&job.id) {
                    let params = Some(run.params.clone());
                    if let Err(e) =
                        me.trigger(&mut inner, &job.id, Trigger::Retry, params, run.attempt + 1)
                    {
                        tracing::error!("重试任务失败: {e:#}");
                    }
                }
            });
        } else {
            self.notify(&job, &run);
        }
    }

    /// 向任务配置的 Webhook 发送执行结果
    fn notify(&self, job: &Job, run: &Run) {
        let Some(me) = self.me.upgrade() else {
            return;
        };
        if job.alert_webhook.is_empty() {
            return;
        }
        let (job, run) = (job.clone(), run.clone());
        tokio::spawn(async move {
            let body = alert::payload(&job.alert_webhook, &me.hostname, &job, &run);
            let note = match alert::send(&job.alert_webhook, &body).await {
                Ok(()) => "[通知已发送]\n".to_string(),
                Err(e) => format!("[{e}]\n"),
            };
            runner::append_log(&me.log_path(&job.id, run.id), &note);
        });
    }

    // ---------- 对外接口 ----------

    pub fn list(&self) -> Result<JobList> {
        let inner = self.lock();
        let mut jobs = Vec::new();
        for id in &inner.order {
            let Some(e) = inner.jobs.get(id) else {
                continue;
            };
            let active = inner.active.get(id);
            jobs.push(JobView {
                job: e.job.clone(),
                next_fire: e.next,
                running: active.map_or(0, |a| a.running.len() as u32),
                queued: active.map_or(0, |a| a.queue.len() as u32),
                last_run: inner.store.last_run(id)?,
            });
        }
        Ok(JobList {
            jobs,
            utc_offset: schedule::utc_offset(),
        })
    }

    pub fn save(&self, job: Job) -> Result<String> {
        let mut inner = self.lock();
        let existing: HashMap<&str, &Job> = inner
            .jobs
            .iter()
            .map(|(id, e)| (id.as_str(), &e.job))
            .collect();
        let mut job = validate::job(job, &existing)?;
        let creating = job.id.is_empty();
        if creating {
            job.id = util::random_hex(6)?;
        }
        let now = util::unix_now();
        inner.store.save_job(&job, now)?;
        if creating {
            inner.order.push(job.id.clone());
        }
        let name = job.name.clone();
        inner.jobs.insert(job.id.clone(), entry(job, now));
        Ok(format!("已保存任务 {name}"))
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<String> {
        let mut inner = self.lock();
        let mut job = inner.jobs.get(id).context("任务不存在")?.job.clone();
        job.enabled = enabled;
        let now = util::unix_now();
        inner.store.save_job(&job, now)?;
        let name = job.name.clone();
        inner.jobs.insert(id.to_string(), entry(job, now));
        let verb = if enabled { "启动" } else { "停止" };
        Ok(format!("已{verb}任务 {name} 的调度"))
    }

    pub fn delete(&self, id: &str) -> Result<String> {
        let mut inner = self.lock();
        let name = inner.jobs.get(id).context("任务不存在")?.job.name.clone();
        if inner
            .active
            .get(id)
            .is_some_and(|a| !a.running.is_empty() || !a.queue.is_empty())
        {
            bail!("任务正在执行或排队中，请先终止");
        }
        let now = util::unix_now();
        // 从其他任务的子任务列表中移除
        let parents: Vec<Job> = inner
            .jobs
            .values()
            .filter(|e| e.job.children.iter().any(|c| c == id))
            .map(|e| e.job.clone())
            .collect();
        for mut parent in parents {
            parent.children.retain(|c| c != id);
            inner.store.save_job(&parent, now)?;
            if let Some(e) = inner.jobs.get_mut(&parent.id) {
                e.job = parent;
            }
        }
        inner.store.delete_job(id)?;
        inner.jobs.remove(id);
        inner.active.remove(id);
        inner.order.retain(|x| x != id);
        // id 来自内存中的任务清单，不会越界
        let _ = fs::remove_dir_all(self.log_dir.join(id));
        Ok(format!("已删除任务 {name}"))
    }

    pub fn trigger_manual(&self, id: &str, params: Option<String>) -> Result<String> {
        if let Some(p) = &params {
            validate::params(p)?;
        }
        let mut inner = self.lock();
        let run_id = self.trigger(&mut inner, id, Trigger::Manual, params, 1)?;
        let run = inner.store.run(run_id)?.context("执行记录不存在")?;
        Ok(match run.status {
            RunStatus::Queued => format!("已加入队列，记录 #{run_id}"),
            RunStatus::Discarded => format!("本次触发被丢弃：{}", run.message),
            _ => format!("已开始执行，记录 #{run_id}"),
        })
    }

    pub fn preview(&self, value: &Schedule) -> Result<Response> {
        let compiled = schedule::compile(value)?;
        let mut times = Vec::new();
        let mut from = util::unix_now();
        while times.len() < 5 {
            let Some(next) = compiled.next_after(from) else {
                break;
            };
            times.push(next);
            from = next;
        }
        Ok(Response::Times {
            times,
            utc_offset: schedule::utc_offset(),
        })
    }

    pub fn runs(
        &self,
        job_id: Option<&str>,
        filter: RunFilter,
        offset: u64,
        limit: u32,
    ) -> Result<RunPage> {
        let (runs, total) = self
            .lock()
            .store
            .runs(job_id, filter, offset, limit.clamp(1, 200))?;
        Ok(RunPage {
            runs,
            total,
            offset,
            utc_offset: schedule::utc_offset(),
        })
    }

    pub fn log(&self, run_id: i64, offset: u64) -> Result<LogChunk> {
        // 先读状态再读文件：状态为已结束时日志一定已写完
        let run = self.lock().store.run(run_id)?.context("执行记录不存在")?;
        let path = self.log_path(&run.job_id, run.id);
        let mut data = Vec::new();
        let mut start = offset;
        let mut length = 0;
        if let Ok(mut file) = fs::File::open(path) {
            length = file.metadata()?.len();
            // 首次读取超大日志时只看末尾
            if offset == 0 && length > LOG_WINDOW {
                start = length - LOG_WINDOW;
            }
            file.seek(SeekFrom::Start(start))?;
            file.take(LOG_CHUNK).read_to_end(&mut data)?;
        }
        let at_end = start + data.len() as u64 >= length;
        // 不把一个多字节字符拆到两段中
        if !(at_end && run.status.finished()) {
            if let Err(e) = std::str::from_utf8(&data) {
                if e.error_len().is_none() {
                    data.truncate(e.valid_up_to());
                }
            }
        }
        let next_offset = start + data.len() as u64;
        let mut text = String::from_utf8_lossy(&data).into_owned();
        if start > offset {
            text.insert_str(0, "…（较早的输出已省略）\n");
        }
        Ok(LogChunk {
            complete: run.status.finished() && next_offset >= length,
            run,
            data: text,
            next_offset,
        })
    }

    pub fn kill(&self, run_id: i64) -> Result<String> {
        let mut inner = self.lock();
        let run = inner.store.run(run_id)?.context("执行记录不存在")?;
        let active = inner
            .active
            .get_mut(&run.job_id)
            .context("该执行已经结束")?;
        if let Some(slot) = active.running.iter_mut().find(|r| r.0 == run_id) {
            let cancel = slot.1.take();
            if let Some(cancel) = cancel {
                let _ = cancel.send("手动终止");
            }
            return Ok(format!("正在终止记录 #{run_id}"));
        }
        let before = active.queue.len();
        active.queue.retain(|id| *id != run_id);
        if active.queue.len() == before {
            bail!("该执行已经结束");
        }
        end_queued(&inner.store, run_id, "手动终止")?;
        Ok(format!("已取消排队中的记录 #{run_id}"))
    }

    pub fn clear(&self, job_id: Option<&str>, before_days: u32) -> Result<String> {
        let removed = {
            let inner = self.lock();
            let before = util::unix_now() - i64::from(before_days) * 86400;
            inner.store.delete_before(job_id, before)?
        };
        self.remove_logs(&removed);
        Ok(format!("已清理 {} 条执行记录", removed.len()))
    }

    pub fn report(&self, days: u32) -> Result<Report> {
        let inner = self.lock();
        Ok(Report {
            jobs_total: inner.jobs.len() as u64,
            jobs_enabled: inner.jobs.values().filter(|e| e.job.enabled).count() as u64,
            running: inner
                .active
                .values()
                .filter(|a| !a.running.is_empty())
                .count() as u64,
            days: inner.store.daily(days.clamp(1, 90))?,
        })
    }
}

fn end_queued(store: &Store, run_id: i64, reason: &str) -> Result<()> {
    if let Some(mut run) = store.run(run_id)? {
        run.status = RunStatus::Killed;
        run.finished_at = Some(util::unix_now());
        run.message = reason.into();
        store.update_run(&run)?;
    }
    Ok(())
}

/// 调度器被丢弃后循环自动结束
async fn tick_loop(weak: Weak<Scheduler>) {
    let mut last = util::unix_now();
    let mut pruned = 0;
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(s) = weak.upgrade() else {
            return;
        };
        let now = util::unix_now();
        if now < last - 60 {
            s.reschedule_all(now);
        }
        last = now;
        s.fire_due(now);
        if now - pruned >= PRUNE_EVERY {
            pruned = now;
            s.prune(now);
        }
    }
}

#[cfg(test)]
mod tests;
