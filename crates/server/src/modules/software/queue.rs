//! 异步任务队列：安装、升级、卸载按提交顺序在后台逐个执行，与客户端连接无关。

use crate::util;
use anyhow::{bail, Context, Result};
use ops_proto::{PackageAction, Software, SoftwareLog, SoftwareTask, TaskState};
use serde::{Deserialize, Serialize};
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

const MAX_QUEUED: usize = 20;
const MAX_FINISHED: usize = 100;
const LOG_CHUNK: u64 = 256 * 1024;
const LOG_WINDOW: u64 = 1024 * 1024;

/// 执行一个任务：输出追加到给定日志文件，成功时返回结果说明
pub type Runner = Arc<
    dyn Fn(SoftwareTask, PathBuf) -> Pin<Box<dyn Future<Output = Result<String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default, Serialize, Deserialize)]
struct State {
    next_id: u64,
    tasks: Vec<SoftwareTask>,
}

pub struct Queue {
    state: Mutex<State>,
    file: PathBuf,
    logs: PathBuf,
    wake: Notify,
}

impl Queue {
    /// 读取历史记录并启动执行协程。上次未执行的任务继续排队。
    pub fn start(paths: &crate::config::Paths, runner: Runner) -> Result<Arc<Queue>> {
        let file = paths.data_dir.join("software-tasks.json");
        let logs = paths.log_dir.join("software");
        util::ensure_dir(&logs, 0o700)?;
        let mut state: State = match fs::read(&file) {
            Ok(data) => serde_json::from_slice(&data)
                .with_context(|| format!("任务记录 {} 已损坏", file.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).with_context(|| format!("读取 {} 失败", file.display())),
        };
        for task in &mut state.tasks {
            if task.state == TaskState::Running {
                task.state = TaskState::Lost;
                task.finished_at = Some(util::unix_now());
                task.message = "执行期间服务端重启，请检查软件状态".into();
            }
        }
        let queue = Arc::new(Queue {
            state: Mutex::new(state),
            file,
            logs,
            wake: Notify::new(),
        });
        queue.save(&queue.lock())?;
        tokio::spawn(work(queue.clone(), runner));
        Ok(queue)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn save(&self, state: &State) -> Result<()> {
        util::write_atomic(&self.file, &serde_json::to_vec(state)?, 0o600)
    }

    fn log_path(&self, id: u64) -> PathBuf {
        self.logs.join(format!("{id}.log"))
    }

    pub fn tasks(&self) -> Vec<SoftwareTask> {
        self.lock().tasks.clone()
    }

    /// 有排队或执行中的任务
    pub fn busy(&self) -> bool {
        self.lock().tasks.iter().any(|t| !t.state.finished())
    }

    /// 加入队列。同一软件同时只能有一个未结束的任务。
    pub fn push(
        &self,
        software: Option<Software>,
        action: PackageAction,
        confirmed_remove: Vec<String>,
    ) -> Result<u64> {
        let mut state = self.lock();
        let pending = || state.tasks.iter().filter(|t| !t.state.finished());
        if pending().count() >= MAX_QUEUED {
            bail!("队列中的任务过多，请等待执行完成");
        }
        if pending().any(|t| t.software == software) {
            bail!(
                "{} 已有任务在队列中",
                software.map_or("刷新软件源", Software::label)
            );
        }
        state.next_id += 1;
        let id = state.next_id;
        state.tasks.push(SoftwareTask {
            id,
            software,
            action,
            confirmed_remove,
            state: TaskState::Queued,
            queued_at: util::unix_now(),
            started_at: None,
            finished_at: None,
            message: String::new(),
        });
        if let Err(e) = self.save(&state) {
            state.tasks.pop();
            return Err(e);
        }
        drop(state);
        self.wake.notify_one();
        Ok(id)
    }

    /// 取消排队中的任务。执行中的包管理器不能中断，否则会损坏软件包数据库。
    pub fn cancel(&self, id: u64) -> Result<String> {
        let mut state = self.lock();
        let task = state
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .context("任务不存在")?;
        match task.state {
            TaskState::Queued => {}
            TaskState::Running => bail!("任务正在执行，中断包管理器会损坏软件包数据库"),
            _ => bail!("任务已经结束"),
        }
        task.state = TaskState::Cancelled;
        task.finished_at = Some(util::unix_now());
        let title = task.title();
        self.save(&state)?;
        Ok(format!("已取消：{title}"))
    }

    pub fn clear(&self) -> Result<String> {
        let mut state = self.lock();
        let (done, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut state.tasks)
            .into_iter()
            .partition(|t| t.state.finished());
        state.tasks = keep;
        self.save(&state)?;
        for task in &done {
            let _ = fs::remove_file(self.log_path(task.id));
        }
        Ok(format!("已清理 {} 条任务记录", done.len()))
    }

    pub fn log(&self, id: u64, offset: u64) -> Result<SoftwareLog> {
        // 先读状态再读文件：状态为已结束时日志一定已写完
        let task = self
            .lock()
            .tasks
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .context("任务不存在")?;
        let (data, next_offset) = read_from(&self.log_path(id), offset, task.state.finished())?;
        Ok(SoftwareLog {
            task,
            data,
            next_offset,
        })
    }

    /// 取出下一个排队任务并标记为执行中
    fn take(&self) -> Option<SoftwareTask> {
        let mut state = self.lock();
        let task = state
            .tasks
            .iter_mut()
            .find(|t| t.state == TaskState::Queued)?;
        task.state = TaskState::Running;
        task.started_at = Some(util::unix_now());
        let task = task.clone();
        if let Err(e) = self.save(&state) {
            tracing::warn!("保存任务队列失败: {e:#}");
        }
        Some(task)
    }

    fn finish(&self, id: u64, result: Result<String>) {
        let mut state = self.lock();
        if let Some(task) = state.tasks.iter_mut().find(|t| t.id == id) {
            task.finished_at = Some(util::unix_now());
            (task.state, task.message) = match result {
                Ok(message) => (TaskState::Success, message),
                Err(e) => (TaskState::Failed, format!("{e:#}")),
            };
        }
        let finished = state.tasks.iter().filter(|t| t.state.finished()).count();
        let mut excess = finished.saturating_sub(MAX_FINISHED);
        state.tasks.retain(|t| {
            let drop = excess > 0 && t.state.finished();
            if drop {
                excess -= 1;
                let _ = fs::remove_file(self.log_path(t.id));
            }
            !drop
        });
        if let Err(e) = self.save(&state) {
            tracing::warn!("保存任务队列失败: {e:#}");
        }
    }
}

pub fn append(path: &Path, text: &str) {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path);
    if let Err(e) = file.and_then(|mut f| f.write_all(text.as_bytes())) {
        tracing::warn!("写入任务日志失败: {e}");
    }
}

/// 从 `offset` 起读取一段日志。首次读取超大日志时只看末尾。
fn read_from(path: &Path, offset: u64, finished: bool) -> Result<(String, u64)> {
    let mut data = Vec::new();
    let mut start = offset;
    let mut length = 0;
    if let Ok(mut file) = fs::File::open(path) {
        length = file.metadata()?.len();
        if offset == 0 && length > LOG_WINDOW {
            start = length - LOG_WINDOW;
        }
        file.seek(SeekFrom::Start(start))?;
        file.take(LOG_CHUNK).read_to_end(&mut data)?;
    }
    // 不把一个多字节字符拆到两段中
    if !(finished && start + data.len() as u64 >= length) {
        if let Err(e) = std::str::from_utf8(&data) {
            if e.error_len().is_none() {
                data.truncate(e.valid_up_to());
            }
        }
    }
    let next = start + data.len() as u64;
    let mut text = String::from_utf8_lossy(&data).into_owned();
    if start > offset {
        text.insert_str(0, "…（较早的输出已省略）\n");
    }
    Ok((text, next))
}

async fn work(queue: Arc<Queue>, runner: Runner) {
    loop {
        let Some(task) = queue.take() else {
            queue.wake.notified().await;
            continue;
        };
        let id = task.id;
        let log = queue.log_path(id);
        // 独立任务：执行过程中的 panic 不能让整个队列停止
        let result = match tokio::spawn(runner(task, log.clone())).await {
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("任务异常退出: {e}")),
        };
        match &result {
            Ok(message) => append(&log, &format!("\n完成：{message}\n")),
            Err(e) => append(&log, &format!("\n失败：{e:#}\n")),
        }
        queue.finish(id, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    fn paths() -> Paths {
        let root =
            std::env::temp_dir().join(format!("opsd-queue-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(root.join("data")).unwrap();
        Paths {
            data_dir: root.join("data"),
            log_dir: root.join("log"),
            ..Paths::default()
        }
    }

    /// 每放行一个许可执行完一个任务；Redis 任务返回失败
    fn gated(gate: Arc<Semaphore>) -> Runner {
        Arc::new(move |task, log| {
            let gate = gate.clone();
            Box::pin(async move {
                append(&log, &format!("开始 {}\n", task.title()));
                gate.acquire().await?.forget();
                anyhow::ensure!(task.software != Some(Software::Redis), "模拟失败");
                Ok("好".to_string())
            })
        })
    }

    async fn until(queue: &Queue, id: u64, state: TaskState) {
        for _ in 0..200 {
            if queue.tasks().iter().any(|t| t.id == id && t.state == state) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("任务 {id} 没有进入 {state:?}: {:?}", queue.tasks());
    }

    #[tokio::test]
    async fn runs_in_order_and_cancels() {
        let paths = paths();
        let gate = Arc::new(Semaphore::new(0));
        let q = Queue::start(&paths, gated(gate.clone())).unwrap();
        let install = PackageAction::Install;
        let a = q.push(Some(Software::Nginx), install, vec![]).unwrap();
        let b = q.push(Some(Software::Redis), install, vec![]).unwrap();
        let c = q.push(Some(Software::Caddy), install, vec![]).unwrap();
        assert!(q.push(Some(Software::Nginx), install, vec![]).is_err());
        until(&q, a, TaskState::Running).await;
        assert_eq!(q.tasks()[1].state, TaskState::Queued);
        assert!(q.cancel(a).is_err());
        q.cancel(c).unwrap();
        gate.add_permits(2);
        until(&q, a, TaskState::Success).await;
        until(&q, b, TaskState::Failed).await;
        assert!(q.tasks()[1].message.contains("模拟失败"));
        assert_eq!(q.tasks()[2].state, TaskState::Cancelled);
        let log = q.log(a, 0).unwrap();
        assert!(log.data.contains("开始 安装 Nginx") && log.data.contains("完成：好"));
        assert!(q.log(a, log.next_offset).unwrap().data.is_empty());
        assert!(!q.busy());
        q.clear().unwrap();
        assert!(q.tasks().is_empty());
        // 编号不复用
        assert!(q.push(None, PackageAction::Refresh, vec![]).unwrap() > c);
    }

    #[tokio::test]
    async fn restart_keeps_queue_and_marks_running_lost() {
        let paths = paths();
        let file = paths.data_dir.join("software-tasks.json");
        let gate = Arc::new(Semaphore::new(0));
        let q = Queue::start(&paths, gated(gate)).unwrap();
        let a = q
            .push(Some(Software::Nginx), PackageAction::Install, vec![])
            .unwrap();
        let b = q
            .push(Some(Software::Caddy), PackageAction::Install, vec![])
            .unwrap();
        until(&q, a, TaskState::Running).await;
        let copy = self::paths();
        fs::copy(&file, copy.data_dir.join("software-tasks.json")).unwrap();
        let again = Queue::start(&copy, gated(Arc::new(Semaphore::new(1)))).unwrap();
        assert_eq!(again.tasks()[0].state, TaskState::Lost);
        until(&again, b, TaskState::Success).await;
    }
}
