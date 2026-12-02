use super::*;
use ops_proto::{Blocking, JobKind, Misfire};
use std::ffi::CStr;
use std::path::Path;

pub fn current_user() -> String {
    // SAFETY: getpwuid 返回的指针立即复制
    unsafe {
        let p = libc::getpwuid(libc::getuid());
        assert!(!p.is_null());
        CStr::from_ptr((*p).pw_name).to_string_lossy().into_owned()
    }
}

struct Fixture {
    dir: PathBuf,
    paths: Paths,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = std::env::temp_dir().join(format!("opsd-job-{}", util::random_hex(8).unwrap()));
        let paths = Paths {
            data_dir: dir.join("data"),
            log_dir: dir.join("log"),
            cron_file: dir.join("cron.d"),
            ..Paths::default()
        };
        util::ensure_dir(&paths.data_dir, 0o711).unwrap();
        util::ensure_dir(&paths.log_dir, 0o755).unwrap();
        Fixture { dir, paths }
    }

    fn start(&self) -> Arc<Scheduler> {
        Scheduler::start(&self.paths, 30).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn manual(name: &str, script: &str) -> Job {
    Job {
        name: name.into(),
        script: script.into(),
        user: current_user(),
        schedule: Schedule::Manual,
        ..Job::default()
    }
}

fn add(s: &Scheduler, job: Job) -> String {
    let name = job.name.clone();
    s.save(job).unwrap();
    s.list()
        .unwrap()
        .jobs
        .into_iter()
        .find(|v| v.job.name == name)
        .unwrap()
        .job
        .id
}

fn runs(s: &Scheduler, id: &str) -> Vec<Run> {
    let mut list = s.runs(Some(id), RunFilter::All, 0, 200).unwrap().runs;
    list.reverse();
    list
}

/// 等待条件成立
async fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("等待超时: {what}");
}

async fn settled(s: &Scheduler, id: &str, count: usize) -> Vec<Run> {
    until("执行结束", || {
        let list = runs(s, id);
        list.len() >= count && list.iter().all(|r| r.status.finished())
    })
    .await;
    runs(s, id)
}

fn log_text(s: &Scheduler, id: i64) -> String {
    s.log(id, 0).unwrap().data
}

#[tokio::test(flavor = "multi_thread")]
async fn output_params_and_children() {
    let f = Fixture::new();
    let s = f.start();
    let child = add(&s, manual("child", "echo child-ran"));
    let mut parent = manual(
        "parent",
        "echo \"arg=$1 env=$OPS_PARAM\"; echo to-stderr >&2; echo ${OPSD_CONFIG:-clean}",
    );
    parent.params = "default".into();
    parent.children = vec![child.clone()];
    let parent = add(&s, parent);

    s.trigger_manual(&parent, Some("hello world".into()))
        .unwrap();
    let done = settled(&s, &parent, 1).await;
    assert_eq!(done[0].status, RunStatus::Success, "{:?}", done[0]);
    assert_eq!(
        log_text(&s, done[0].id),
        "arg=hello world env=hello world\nto-stderr\nclean\n"
    );
    let triggered = settled(&s, &child, 1).await;
    assert_eq!(triggered[0].trigger, Trigger::Parent);
    assert!(log_text(&s, triggered[0].id).contains("child-ran"));
    // 脚本文件执行后即删除
    assert_eq!(
        fs::read_dir(f.paths.data_dir.join("jobs")).unwrap().count(),
        0
    );
    // 删除子任务时从父任务中摘除
    s.delete(&child).unwrap();
    assert!(s.list().unwrap().jobs[0].job.children.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_kills_process_tree_and_retries() {
    let f = Fixture::new();
    let s = f.start();
    let marker = f.dir.join("survived");
    let mut job = manual(
        "slow",
        &format!("(sleep 4; touch '{}') & sleep 30", marker.display()),
    );
    job.timeout_secs = 1;
    job.retries = 1;
    job.retry_interval_secs = 1;
    let id = add(&s, job);
    s.trigger_manual(&id, None).unwrap();
    let done = settled(&s, &id, 2).await;
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|r| r.status == RunStatus::Timeout));
    assert_eq!((done[1].trigger, done[1].attempt), (Trigger::Retry, 2));
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!Path::new(&marker).exists(), "后台子进程应一并终止");
    // 重试次数用尽后不再触发
    assert_eq!(runs(&s, &id).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn blocking_strategies() {
    let f = Fixture::new();
    let s = f.start();

    let mut serial = manual("serial", "sleep 0.3");
    serial.blocking = Blocking::Serial;
    let serial = add(&s, serial);
    s.trigger_manual(&serial, None).unwrap();
    assert!(s.trigger_manual(&serial, None).unwrap().contains("队列"));
    assert!(s.delete(&serial).is_err(), "执行中不能删除");
    let done = settled(&s, &serial, 2).await;
    assert!(done.iter().all(|r| r.status == RunStatus::Success));
    assert!(done[1].started_at >= done[0].finished_at);

    let mut discard = manual("discard", "sleep 0.3");
    discard.blocking = Blocking::DiscardLater;
    let discard = add(&s, discard);
    s.trigger_manual(&discard, None).unwrap();
    assert!(s.trigger_manual(&discard, None).unwrap().contains("丢弃"));
    let done = settled(&s, &discard, 2).await;
    assert_eq!(done[0].status, RunStatus::Success);
    assert_eq!(done[1].status, RunStatus::Discarded);

    let mut cover = manual("cover", "sleep 1");
    cover.blocking = Blocking::CoverEarlier;
    let cover = add(&s, cover);
    for _ in 0..3 {
        s.trigger_manual(&cover, None).unwrap();
    }
    let done = settled(&s, &cover, 3).await;
    assert_eq!(done[0].status, RunStatus::Killed);
    assert_eq!(done[1].status, RunStatus::Killed);
    assert_eq!(done[2].status, RunStatus::Success);
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_follow_log_and_clear() {
    let f = Fixture::new();
    let s = f.start();
    let id = add(&s, manual("long", "echo 开始; sleep 30"));
    s.trigger_manual(&id, None).unwrap();
    s.trigger_manual(&id, None).unwrap();
    let list = runs(&s, &id);
    until("有输出", || log_text(&s, list[0].id).contains("开始")).await;
    let chunk = s.log(list[0].id, 0).unwrap();
    assert!(!chunk.complete);
    assert!(s
        .log(list[0].id, chunk.next_offset)
        .unwrap()
        .data
        .is_empty());
    s.kill(list[1].id).unwrap();
    s.kill(list[0].id).unwrap();
    let done = settled(&s, &id, 2).await;
    assert!(done.iter().all(|r| r.status == RunStatus::Killed));
    assert!(s.log(done[0].id, 0).unwrap().complete);
    assert!(s.kill(done[0].id).is_err());
    let report = s.report(7).unwrap();
    assert_eq!(report.days.len(), 7);
    assert_eq!(report.days[6].other, 2);
    s.clear(Some(&id), 0).unwrap();
    assert!(runs(&s, &id).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_python_and_missing_user() {
    let f = Fixture::new();
    let s = f.start();
    let fail = add(&s, manual("fail", "exit 3"));
    s.trigger_manual(&fail, None).unwrap();
    let done = settled(&s, &fail, 1).await;
    assert_eq!(
        (done[0].status, done[0].exit_code),
        (RunStatus::Failed, Some(3))
    );
    assert_eq!(s.runs(None, RunFilter::Problem, 0, 10).unwrap().total, 1);
    if crate::exec::which("python3").is_some() {
        let mut py = manual("py", "import sys\nprint('py', sys.argv[1])");
        py.kind = JobKind::Python;
        let py = add(&s, py);
        s.trigger_manual(&py, Some("x".into())).unwrap();
        let done = settled(&s, &py, 1).await;
        assert_eq!(log_text(&s, done[0].id), "py x\n");
    }
    let mut bad = manual("bad", "true");
    bad.user = "no_such_user_x".into();
    assert!(s.save(bad).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_fire_and_survive_restart() {
    let f = Fixture::new();
    let id = {
        let s = f.start();
        let mut job = manual("tick", "date +%s");
        job.schedule = Schedule::Cron("* * * * * *".into());
        job.blocking = Blocking::DiscardLater;
        let id = add(&s, job);
        until("按秒触发", || runs(&s, &id).len() >= 2).await;
        assert!(runs(&s, &id).iter().all(|r| r.trigger == Trigger::Schedule));
        s.set_enabled(&id, false).unwrap();
        settled(&s, &id, 2).await;
        let count = runs(&s, &id).len();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(runs(&s, &id).len(), count, "停止后不应再触发");
        assert!(s.list().unwrap().jobs[0].next_fire.is_none());
        id
    };
    let s = f.start();
    assert_eq!(s.list().unwrap().jobs[0].job.id, id);
    assert!(!runs(&s, &id).is_empty(), "执行记录应持久化");
}

#[tokio::test(flavor = "multi_thread")]
async fn misfire_and_lost_runs() {
    let f = Fixture::new();
    // 直接写入一小时前处理过调度的任务，模拟停机
    {
        let store = Store::open(&f.paths.data_dir.join("jobs.db")).unwrap();
        let old = util::unix_now() - 3600;
        for (id, misfire) in [("once", Misfire::FireOnce), ("skip", Misfire::Skip)] {
            let mut job = manual(id, "true");
            job.id = id.into();
            job.schedule = Schedule::Interval { secs: 600 };
            job.misfire = misfire;
            store.save_job(&job, old).unwrap();
        }
        store
            .insert_run(&Run {
                id: 0,
                job_id: "skip".into(),
                job_name: "skip".into(),
                trigger: Trigger::Manual,
                params: String::new(),
                status: RunStatus::Running,
                exit_code: None,
                attempt: 1,
                queued_at: old,
                started_at: Some(old),
                finished_at: None,
                message: String::new(),
            })
            .unwrap();
    }
    let s = f.start();
    let once = settled(&s, "once", 1).await;
    assert_eq!(once.len(), 1);
    assert_eq!(once[0].trigger, Trigger::Misfire);
    let skip = runs(&s, "skip");
    assert_eq!(skip.len(), 1);
    assert_eq!(skip[0].status, RunStatus::Lost);
}

#[tokio::test(flavor = "multi_thread")]
async fn migrates_old_cron_tasks() {
    let f = Fixture::new();
    fs::write(
        f.paths.data_dir.join("tasks.json"),
        format!(
            r#"[{{"id":"ab12","name":"旧任务","schedule":"0 3 * * 7","user":"{}","command":"true","enabled":true}},
               {{"id":"cd34","name":"开机","schedule":"@reboot","user":"root","command":"true","enabled":true}}]"#,
            current_user()
        ),
    )
    .unwrap();
    fs::write(&f.paths.cron_file, "old").unwrap();
    let s = f.start();
    let jobs = s.list().unwrap().jobs;
    assert_eq!(jobs.len(), 2);
    assert!(jobs[0].next_fire.is_some());
    assert_eq!(jobs[1].job.schedule, Schedule::Manual);
    assert!(!jobs[1].job.enabled);
    assert!(!f.paths.cron_file.exists());
    assert!(!f.paths.data_dir.join("tasks.json").exists());
}

/// 真实服务器上的 /etc/cron.d 文件（会议管理）：每一行都能迁移为合法任务并排上下一次执行时间
#[tokio::test(flavor = "multi_thread")]
async fn real_world_cron_file_migrates_into_valid_jobs() {
    const FILE: &str = "SHELL=/bin/bash\nPATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\nAPP=/data/www/meeting.renzehealth.cn\nLOG=/var/log/meeting-cron\n*/3 * * * *  www-data  cd $APP && php index.php daemons/check_meeting_status/check >> $LOG/check_meeting_status.log 2>&1\n30 9 * * *   www-data  cd $APP && php index.php daemons/meeting/check_meeting_data >> $LOG/check_meeting_data.log 2>&1\n30 0 * * *   root      /usr/local/sbin/backup-pep-dev.sh >> $LOG/db_backup.log 2>&1\n* * * * *    www-data  cd $APP && php index.php daemons/bills/batch_payment >> $LOG/batch_payment.log 2>&1\n*/5 * * * *  www-data  cd $APP && php index.php daemons/bills/auto_query_pay_result >> $LOG/auto_query_pay_result.log 2>&1\n30 8 * * *   www-data  cd $APP && php index.php daemons/bills/auto_batch_payment >> $LOG/auto_batch_payment.log 2>&1\n0 12 * * *   www-data  cd $APP && php index.php daemons/bills/auto_notenough_confirm >> $LOG/auto_notenough_confirm.log 2>&1\n30 7 5 * *   www-data  cd $APP && php index.php daemons/bills/month >> $LOG/bills_month.log 2>&1\n30 7 10 * *  www-data  cd $APP && php index.php daemons/bills/auto_confirm >> $LOG/auto_confirm.log 2>&1\n7 11 * * *   www-data  cd $APP && php index.php daemons/bills/auto_query_payment_returns >> $LOG/auto_query_payment_returns.log 2>&1\n37 11 * * *  www-data  cd $APP && php index.php daemons/bills/auto_query_e_receipt >> $LOG/auto_query_e_receipt.log 2>&1\n";
    let f = Fixture::new();
    let s = f.start();
    let entries = crate::modules::cron::parse(
        FILE,
        &crate::modules::cron::Format::System,
        "/etc/cron.d/meeting-renzehealth",
    );
    assert_eq!(entries.len(), 11);
    assert!(entries.iter().all(|e| e.unsupported.is_none()));
    for mut e in entries {
        // 本机没有 www-data 用户，换成当前用户
        e.user = current_user();
        s.save(crate::modules::cron::job_of(&e)).unwrap();
    }
    let list = s.list().unwrap().jobs;
    assert_eq!(list.len(), 11);
    assert!(list.iter().all(|v| v.job.enabled && v.next_fire.is_some()));
    assert!(list
        .iter()
        .any(|v| v.job.name == "bills/batch_payment" && v.job.blocking == Blocking::DiscardLater));
}
