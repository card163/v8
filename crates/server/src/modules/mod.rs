pub mod agent;
pub mod certs;
pub mod cron;
pub mod docker;
pub mod exec_stream;
pub mod files;
pub mod jobs;
pub mod mysql;
pub mod settings;
pub mod sites;
pub mod software;
pub mod storage;
pub mod system;
pub mod web;

use crate::config::Paths;
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::{Request, Response};
use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

pub struct Context {
    pub paths: Paths,
    /// 串行化 Web 配置修改，避免回滚相互覆盖
    pub web_lock: tokio::sync::Mutex<()>,
    jobs: OnceLock<Arc<jobs::Scheduler>>,
    software: OnceLock<Arc<software::Queue>>,
    /// 含凭据、任务库等的目录，文件管理不开放访问
    private: Mutex<Vec<PathBuf>>,
}

impl Context {
    pub fn new(paths: Paths) -> Self {
        let private = Mutex::new(vec![paths.data_dir.clone()]);
        Context {
            private,
            paths,
            web_lock: Default::default(),
            jobs: OnceLock::new(),
            software: OnceLock::new(),
        }
    }

    /// 追加文件管理不可访问的路径
    pub fn protect(&self, paths: Vec<PathBuf>) {
        let mut list = self.private.lock().unwrap();
        for p in paths {
            list.push(std::fs::canonicalize(&p).unwrap_or(p));
        }
    }

    pub fn private_paths(&self) -> Vec<PathBuf> {
        self.private.lock().unwrap().clone()
    }

    /// 创建运行所需目录。任务以普通用户运行时需要能穿越数据目录读取脚本。
    pub fn prepare(&self) -> Result<()> {
        let p = &self.paths;
        util::ensure_dir(&p.data_dir, 0o711)?;
        util::ensure_dir(&p.log_dir, 0o755)?;
        util::ensure_dir(&p.backup_dir, 0o700)?;
        util::ensure_dir(&p.cert_dir, 0o755)
    }

    /// 启动任务调度器（需在 tokio 运行时中调用）
    pub fn start_jobs(&self, retention_days: u32) -> Result<()> {
        let scheduler = jobs::Scheduler::start(&self.paths, retention_days)?;
        self.jobs
            .set(scheduler)
            .map_err(|_| anyhow::anyhow!("任务调度器已启动"))
    }

    /// 启动软件安装队列（需在 tokio 运行时中调用）
    pub fn start_software(&self) -> Result<()> {
        let queue = software::Queue::start(&self.paths, software::system_runner())?;
        self.software
            .set(queue)
            .map_err(|_| anyhow::anyhow!("软件任务队列已启动"))
    }

    fn software(&self) -> Result<&Arc<software::Queue>> {
        self.software.get().context("软件任务队列未启动")
    }

    fn jobs(&self) -> Result<&Arc<jobs::Scheduler>> {
        self.jobs.get().context("任务调度器未启动")
    }

    pub fn audit(&self, user: &str, ip: IpAddr, action: &str) {
        let line = format!(
            "{}Z user={user:?} ip={ip} {action}\n",
            util::timestamp(util::unix_now())
        );
        let res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.paths.log_dir.join("audit.log"))
            .and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = res {
            tracing::warn!("写入审计日志失败: {e}");
        }
    }
}

/// 审计摘要。绝不包含密码、私钥、环境变量或文件内容。
pub fn summary(req: &Request) -> String {
    use Request::*;
    match req {
        ChangePassword { .. } => "change-password".into(),
        ServiceControl { service, action } => format!("service {service:?} {action:?}"),
        WebWrite { path, reload, .. } => format!("web write {path:?} reload={reload}"),
        WebDelete { path, .. } => format!("web delete {path:?}"),
        WebSetEnabled { path, enabled } => format!("web set-enabled {path:?} {enabled}"),
        WebCreateSite { server, site } => format!("web create-site {server:?} {:?}", site.name),
        DbCreate { name } => format!("db create {name:?}"),
        DbDrop { name } => format!("db drop {name:?}"),
        DbUserCreate { user, host, .. } => format!("db user-create {user:?}@{host:?}"),
        DbUserDrop { user, host } => format!("db user-drop {user:?}@{host:?}"),
        DbUserPassword { user, host, .. } => format!("db user-password {user:?}@{host:?}"),
        DbGrant {
            user,
            host,
            database,
            readonly,
        } => format!("db grant {database:?} to {user:?}@{host:?} readonly={readonly}"),
        DbRevoke {
            user,
            host,
            database,
        } => format!("db revoke {database:?} from {user:?}@{host:?}"),
        DbBackup { name } => format!("db backup {name:?}"),
        DbRestore { file } => format!("db restore {file:?}"),
        DbBackupDelete { file } => format!("db backup-delete {file:?}"),
        DockerContainerAction { id, action } => format!("docker {action:?} {id:?}"),
        DockerPull { image } => format!("docker pull {image:?}"),
        DockerImageRemove { id } => format!("docker rmi {id:?}"),
        DockerRun(r) => format!(
            "docker run image={:?} name={:?} ports={:?} volumes={:?}",
            r.image, r.name, r.ports, r.volumes
        ),
        CertSelfSigned { name, .. } => format!("cert self-signed {name:?}"),
        CertUpload { name, .. } => format!("cert upload {name:?}"),
        CertDelete { name, source } => format!("cert delete {name:?} {source:?}"),
        CertIssue {
            domains, staging, ..
        } => format!("cert issue {domains:?} staging={staging}"),
        CertRenew => "cert renew".into(),
        CronImport { ids, comment_out } => {
            format!("cron import count={} comment_out={comment_out}", ids.len())
        }
        SettingsSet(s) => format!(
            "settings set site_dir={:?} backup_dir={:?}",
            s.site_dir, s.backup_dir
        ),
        FileRead { path } => format!("file read {path:?}"),
        FileDownload { path, .. } => format!("file download {path:?}"),
        FileUpload {
            path, done: true, ..
        } => format!("file upload finished {path:?}"),
        FileUpload { path, .. } => format!("file upload started {path:?}"),
        FileOperate(op) => file_summary(op),
        SiteUpdate { path, change, .. } => format!("site update {path:?} {}", change.label()),
        SiteSetEnabled { path, enabled } => format!("site set-enabled {path:?} {enabled}"),
        SoftwareApply {
            software, action, ..
        } => format!("software {action:?} {software:?}"),
        SoftwareService { software, action } => format!("software {software:?} {action:?}"),
        ExecRun { command, cwd, .. } => {
            let command: String = command.chars().take(500).collect();
            format!("exec {command:?} cwd={cwd:?}")
        }
        ExecStart { command, cwd, .. } => {
            let command: String = command.chars().take(500).collect();
            format!("exec-stream {command:?} cwd={cwd:?}")
        }
        ExecKill { id } => format!("exec-stream kill {id}"),
        ExecReadFile { path } => format!("exec read {path:?}"),
        ExecWriteFile { path, content } => format!("exec write {path:?} bytes={}", content.len()),
        SoftwareTaskCancel { id } => format!("software cancel task={id}"),
        SoftwareTaskClear => "software clear-tasks".into(),
        StorageSave(s) => format!(
            "storage save id={:?} name={:?} provider={:?} bucket={:?} mount={:?}",
            s.id, s.name, s.provider, s.bucket, s.mount_path
        ),
        StorageDelete { id } => format!("storage delete {id:?}"),
        StorageMount { id } => format!("storage mount {id:?}"),
        StorageUnmount { id } => format!("storage unmount {id:?}"),
        StorageInstall => "storage install-rclone".into(),
        StorageUseAsBackup { id } => format!("storage use-as-backup {id:?}"),
        JobSave(j) => format!(
            "job save id={:?} name={:?} kind={:?} user={:?} enabled={}",
            j.id, j.name, j.kind, j.user, j.enabled
        ),
        JobDelete { id } => format!("job delete {id:?}"),
        JobSetEnabled { id, enabled } => format!("job set-enabled {id:?} {enabled}"),
        JobTrigger { id, .. } => format!("job trigger {id:?}"),
        RunKill { run_id } => format!("job kill run={run_id}"),
        RunClear {
            job_id,
            before_days,
        } => format!("job clear-runs job={job_id:?} before_days={before_days}"),
        _ => "read".into(),
    }
}

/// 文件操作摘要：只记路径，不记内容
fn file_summary(op: &ops_proto::FileOp) -> String {
    use ops_proto::FileOp::*;
    let detail = match op {
        Create { path, .. } | Save { path, .. } | AbortUpload { path, .. } => format!("{path:?}"),
        Rename { path, name } => format!("{path:?} -> {name:?}"),
        Transfer { paths, target, .. } => format!("{paths:?} -> {target:?}"),
        Delete { paths, permanent } => format!("{paths:?} permanent={permanent}"),
        Permissions {
            paths,
            mode,
            owner,
            group,
            recursive,
        } => format!("{paths:?} {mode:?} {owner:?}:{group:?} recursive={recursive}"),
        Compress { paths, archive, .. } => format!("{paths:?} -> {archive:?}"),
        Extract { archive, target } => format!("{archive:?} -> {target:?}"),
        Restore { id } => format!("{id:?}"),
        Purge { id } => format!("{id:?}"),
    };
    // 批量操作的路径可能很多
    let detail: String = detail.chars().take(2000).collect();
    format!("file {} {detail}", op.label())
}

pub async fn dispatch(ctx: &Context, req: Request) -> Result<Response> {
    use Request::*;
    match req {
        ChangePassword { .. } => bail!("该请求由认证层处理"),
        SystemInfo => system::info().await.map(Response::System),
        ServiceControl { service, action } => {
            system::control(service, action).await.map(Response::Ok)
        }

        FileList { path } => files::list(ctx, &path).map(Response::Listing),
        FileSearch { path, query } => files::search(ctx, &path, &query).map(Response::Listing),
        FileRead { path } => files::read(ctx, &path).map(Response::TextFile),
        FileDownload { path, offset } => files::download(ctx, &path, offset).map(Response::Chunk),
        FileUpload {
            path,
            id,
            offset,
            data,
            done,
            overwrite,
        } => files::upload(ctx, &path, &id, offset, &data, done, overwrite).map(Response::Ok),
        FileOperate(op) => files::operate(ctx, op).await.map(Response::Ok),
        FileSize { path } => files::size(ctx, &path).await.map(Response::Text),
        TrashList => files::trash_list(ctx).map(Response::Trash),
        SettingsGet => settings::get(ctx).map(Response::Settings),
        SettingsSet(s) => settings::set(ctx, &s).map(Response::Ok),
        SiteList { server } => sites::list(ctx, server).map(Response::Sites),
        SiteGet { server, path } => {
            sites::get(ctx, server, &path).map(|d| Response::Site(Box::new(d)))
        }
        SiteUpdate {
            path,
            revision,
            change,
        } => sites::update(ctx, &path, &revision, change)
            .await
            .map(Response::Ok),
        SiteSetEnabled { path, enabled } => sites::set_enabled(ctx, &path, enabled)
            .await
            .map(Response::Ok),
        SiteLogs { path, error, lines } => {
            sites::logs(ctx, &path, error, lines).map(Response::Text)
        }
        WebFiles { server } => web::files(ctx, server).map(Response::Files),
        WebRead { server, path } => web::read(ctx, server, &path).map(Response::Text),
        WebWrite {
            server,
            path,
            content,
            reload,
        } => web::write(ctx, server, &path, &content, reload)
            .await
            .map(Response::Ok),
        WebDelete { server, path } => web::delete(ctx, server, &path).await.map(Response::Ok),
        WebSetEnabled { path, enabled } => web::set_enabled(ctx, &path, enabled)
            .await
            .map(Response::Ok),
        WebCreateSite { server, site } => {
            web::create_site(ctx, server, &site).await.map(Response::Ok)
        }
        WebTest { server } => web::test(ctx, server).await.map(Response::Text),
        WebLogs { server, lines } => web::logs(ctx, server, lines).await.map(Response::Text),

        DbList => mysql::databases(ctx).await.map(Response::Table),
        DbCreate { name } => mysql::create_db(ctx, &name).await.map(Response::Ok),
        DbDrop { name } => mysql::drop_db(ctx, &name).await.map(Response::Ok),
        DbUsers => mysql::users(ctx).await.map(Response::Table),
        DbUserCreate {
            user,
            host,
            password,
        } => mysql::create_user(ctx, &user, &host, &password)
            .await
            .map(Response::Ok),
        DbUserDrop { user, host } => mysql::drop_user(ctx, &user, &host).await.map(Response::Ok),
        DbUserPassword {
            user,
            host,
            password,
        } => mysql::set_password(ctx, &user, &host, &password)
            .await
            .map(Response::Ok),
        DbGrant {
            user,
            host,
            database,
            readonly,
        } => mysql::grant(ctx, &user, &host, &database, readonly)
            .await
            .map(Response::Ok),
        DbRevoke {
            user,
            host,
            database,
        } => mysql::revoke(ctx, &user, &host, &database)
            .await
            .map(Response::Ok),
        DbProcesses => mysql::processes(ctx).await.map(Response::Table),
        DbBackup { name } => mysql::backup(ctx, &name).await.map(Response::Ok),
        DbBackups => mysql::backups(ctx).map(Response::Table),
        DbRestore { file } => mysql::restore(ctx, &file).await.map(Response::Ok),
        DbBackupDelete { file } => mysql::delete_backup(ctx, &file).map(Response::Ok),

        DockerContainers => docker::containers().await.map(Response::Table),
        DockerContainerAction { id, action } => docker::action(&id, action).await.map(Response::Ok),
        DockerLogs { id, lines } => docker::logs(&id, lines).await.map(Response::Text),
        DockerInspect { id } => docker::inspect(&id).await.map(Response::Text),
        DockerStats => docker::stats().await.map(Response::Table),
        DockerImages => docker::images().await.map(Response::Table),
        DockerPull { image } => docker::pull(&image).await.map(Response::Ok),
        DockerImageRemove { id } => docker::remove_image(&id).await.map(Response::Ok),
        DockerRun(spec) => docker::run_container(ctx, &spec).await.map(Response::Ok),
        DockerVolumes => docker::volumes().await.map(Response::Table),
        DockerNetworks => docker::networks().await.map(Response::Table),

        CertList => certs::list(ctx).map(Response::Certs),
        CertSelfSigned {
            name,
            domains,
            days,
        } => certs::self_signed(ctx, &name, &domains, days).map(Response::Ok),
        CertUpload {
            name,
            cert_pem,
            key_pem,
        } => certs::upload(ctx, &name, &cert_pem, &key_pem).map(Response::Ok),
        CertDelete { name, source } => certs::delete(ctx, &name, source).await.map(Response::Ok),
        CertIssue {
            domains,
            email,
            webroot,
            staging,
        } => certs::issue(&domains, &email, webroot.as_deref(), staging)
            .await
            .map(Response::Ok),
        CertRenew => certs::renew().await.map(Response::Ok),

        JobList { .. } => ctx.jobs()?.list().map(Response::Jobs),
        JobSave(job) => ctx.jobs()?.save(*job).map(Response::Ok),
        JobDelete { id } => ctx.jobs()?.delete(&id).map(Response::Ok),
        JobSetEnabled { id, enabled } => ctx.jobs()?.set_enabled(&id, enabled).map(Response::Ok),
        JobTrigger { id, params } => ctx.jobs()?.trigger_manual(&id, params).map(Response::Ok),
        JobPreview { schedule } => ctx.jobs()?.preview(&schedule),
        RunList {
            job_id,
            filter,
            offset,
            limit,
            ..
        } => ctx
            .jobs()?
            .runs(job_id.as_deref(), filter, offset, limit)
            .map(Response::Runs),
        RunLog { run_id, offset, .. } => ctx
            .jobs()?
            .log(run_id, offset)
            .map(|c| Response::Log(Box::new(c))),
        RunKill { run_id } => ctx.jobs()?.kill(run_id).map(Response::Ok),
        RunClear {
            job_id,
            before_days,
        } => ctx
            .jobs()?
            .clear(job_id.as_deref(), before_days)
            .map(Response::Ok),
        JobReport { days } => ctx.jobs()?.report(days).map(Response::Report),
        CronSystem => cron::system(ctx).map(Response::Text),
        CronEntries => cron::entries(ctx).await.map(Response::CronEntries),
        CronImport { ids, comment_out } => {
            cron::import(ctx, &ids, comment_out).await.map(Response::Ok)
        }
        StorageList => storage::list(ctx).await.map(Response::Storage),
        StorageSave(spec) => storage::save_remote(ctx, &spec).await.map(Response::Ok),
        StorageDelete { id } => storage::delete(ctx, &id).await.map(Response::Ok),
        StorageTest { id } => storage::test(ctx, &id).await.map(Response::Ok),
        StorageMount { id } => storage::mount(ctx, &id).await.map(Response::Ok),
        StorageUnmount { id } => storage::unmount(ctx, &id).await.map(Response::Ok),
        StorageInstall => storage::install().await.map(Response::Ok),
        StorageUseAsBackup { id } => storage::use_as_backup(ctx, &id).await.map(Response::Ok),
        ExecRun {
            command,
            cwd,
            timeout_secs,
        } => agent::run(&command, cwd.as_deref(), timeout_secs)
            .await
            .map(Response::Exec),
        ExecStart {
            command,
            cwd,
            timeout_secs,
        } => exec_stream::start(&command, cwd.as_deref(), timeout_secs).map(Response::Ok),
        ExecPoll {
            id,
            offset,
            wait_ms,
        } => exec_stream::poll(&id, offset, wait_ms)
            .await
            .map(Response::ExecChunk),
        ExecKill { id } => exec_stream::kill(&id).map(Response::Ok),
        ExecReadFile { path } => agent::read(&path).map(Response::Text),
        ExecWriteFile { path, content } => agent::write(&path, &content).map(Response::Ok),
        SoftwareList => software::list(ctx.software()?)
            .await
            .map(Response::Software),
        SoftwarePlan { software, action } => software::plan(ctx.software()?, software, action)
            .await
            .map(Response::Plan),
        SoftwareApply {
            software,
            action,
            confirmed_remove,
        } => software::submit(ctx.software()?, software, action, confirmed_remove)
            .await
            .map(Response::Ok),
        SoftwareQueue { .. } => Ok(Response::TaskQueue(ctx.software()?.tasks())),
        SoftwareTaskLog { id, offset, .. } => ctx
            .software()?
            .log(id, offset)
            .map(|l| Response::TaskLog(Box::new(l))),
        SoftwareTaskCancel { id } => ctx.software()?.cancel(id).map(Response::Ok),
        SoftwareTaskClear => ctx.software()?.clear().map(Response::Ok),
        SoftwareService { software, action } => {
            software::control(software, action).await.map(Response::Ok)
        }
        SoftwareLogs { software, lines } => {
            software::logs(software, lines).await.map(Response::Text)
        }
    }
}
