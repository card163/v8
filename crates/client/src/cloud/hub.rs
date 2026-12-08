//! 云安全组的数据与后台任务。
//!
//! 云厂商 AccessKey 随客户端的总密码保险库加密保存；界面只读取这里的状态，
//! 所有网络请求都在 tokio 运行时中执行，完成后通过通道回到界面线程更新状态。

use super::guard::{self, Item, State, Status, Watch};
use super::{Cloud, Detail, Group, Instance, Provider, Region, Rule};
use crate::vault::Vault;
use ops_client::i18n::tr;
use ops_client::tf;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::Notify;

const VAULT_ADDRESS: &str = "cloud";
const VAULT_USER: &str = "accounts";
/// 公网 IP 检测间隔
const INTERVAL: Duration = Duration::from_secs(30);
/// 同一 IP 持续未放行时，每隔多久再提醒一次
const RENOTIFY: Duration = Duration::from_secs(600);

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub uid: String,
    #[serde(default)]
    pub provider: Provider,
    pub name: String,
    pub id: String,
    pub secret: String,
}

impl Account {
    fn cloud(&self, via_proxy: bool) -> Result<Cloud, String> {
        let http = guard::build_client(via_proxy).map_err(|e| format!("{e:#}"))?;
        Ok(Cloud::new(&http, self.provider, &self.id, &self.secret))
    }
}

/// 保存在保险库中的内容
#[derive(Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    accounts: Vec<Account>,
    #[serde(default)]
    watches: Vec<Watch>,
    #[serde(default)]
    links: Vec<Link>,
}

/// 服务器与云主机的对应关系：服务器地址命中云主机的 IP 时保存，下次直接进入它的安全组
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    /// 服务器地址（不含端口）
    pub host: String,
    pub uid: String,
    pub region: String,
    pub instance_id: String,
}

/// 数据的加载状态
#[derive(Default)]
pub enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Success,
    Warning,
    Error,
}

/// 需要提示给用户的结果
pub struct Note {
    pub level: Level,
    pub text: String,
}

/// 后台任务读取的当前账号与守护列表
#[derive(Default)]
struct Shared {
    account: Option<Account>,
    watches: Vec<Watch>,
}

type Apply = Box<dyn FnOnce(&mut Hub) + Send>;

pub struct Hub {
    handle: Handle,
    ctx: eframe::egui::Context,
    tx: Sender<Apply>,
    rx: Receiver<Apply>,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Notify>,
    /// 保险库解锁后才会读取
    data: Option<Data>,
    dirty: bool,
    /// 当前登录的云账号
    pub active: Option<String>,
    /// 账号或区域切换时递增，用来丢弃过期的结果
    epoch: u64,
    pub region: String,
    pub regions: Load<Vec<Region>>,
    pub groups: Load<Vec<Group>>,
    pub selected: Option<String>,
    pub detail: Load<Detail>,
    pub instances: Load<Vec<Instance>>,
    /// 正在执行的操作
    pub busy: HashSet<String>,
    /// 最近一次操作的结果，显示在页面上
    pub result: Option<(Level, String)>,
    /// 待显示为通知的结果，由主界面取走
    pub notes: Vec<Note>,
    pub status: Status,
    /// 本机公网 IP（添加规则时一键填入）：None 为未检测
    pub local_ip: Option<Result<String, String>>,
    pub detecting: bool,
    /// 持续未放行时上次提醒的时刻
    notified: HashMap<String, Instant>,
    /// 当前连接的服务器地址
    server: Option<String>,
    /// 正在跟随的服务器关联：登录账号、切换区域，读到云主机后选中它的安全组
    pending: Option<Link>,
    /// 界面需要切到“安全组”标签
    pub goto_groups: bool,
}

impl Hub {
    pub fn new(handle: Handle, ctx: eframe::egui::Context) -> Hub {
        let (tx, rx) = channel();
        let hub = Hub {
            handle,
            ctx,
            tx,
            rx,
            shared: Arc::default(),
            wake: Arc::default(),
            data: None,
            dirty: false,
            active: None,
            epoch: 0,
            region: String::new(),
            regions: Load::Idle,
            groups: Load::Idle,
            selected: None,
            detail: Load::Idle,
            instances: Load::Idle,
            busy: HashSet::new(),
            result: None,
            notes: Vec::new(),
            status: Status::default(),
            local_ip: None,
            detecting: false,
            notified: HashMap::new(),
            server: None,
            pending: None,
            goto_groups: false,
        };
        hub.start_guard();
        hub
    }

    // ---------- 保险库 ----------

    /// 是否有守护的安全组没有放行本机公网 IP
    pub fn alerting(&self) -> bool {
        self.status.items.iter().any(|i| i.state == State::Missing)
    }

    /// 保险库已解锁但还没读取时读取账号。返回是否可用。
    pub fn load(&mut self, vault: &Vault) -> bool {
        if self.data.is_some() {
            return true;
        }
        if !vault.unlocked() {
            return false;
        }
        self.data = Some(
            vault
                .get(VAULT_ADDRESS, VAULT_USER)
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
        );
        self.sync();
        true
    }

    /// 把有改动的账号写回保险库
    pub fn flush(&mut self, vault: &mut Vault) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(data) = &self.data else {
            return;
        };
        let saved = serde_json::to_string(data)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                vault
                    .set(VAULT_ADDRESS, VAULT_USER, &text)
                    .map_err(|e| format!("{e:#}"))
            });
        if let Err(e) = saved {
            self.note(Level::Error, tf!("保存云账号失败：{}", e));
        }
    }

    /// 保险库被重置后丢弃内存中的账号
    pub fn forget(&mut self) {
        self.data = None;
        self.active = None;
        self.reset_views();
        self.sync();
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.sync();
    }

    /// 更新后台检测使用的账号与守护列表
    fn sync(&mut self) {
        let account = self.account().cloned();
        let watches = match (&self.data, &account) {
            (Some(d), Some(a)) => d
                .watches
                .iter()
                .filter(|w| w.uid == a.uid)
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        *self.shared.lock().unwrap() = Shared { account, watches };
        self.wake.notify_one();
    }

    // ---------- 账号 ----------

    pub fn accounts(&self) -> &[Account] {
        self.data.as_ref().map_or(&[], |d| &d.accounts)
    }

    pub fn account(&self) -> Option<&Account> {
        let uid = self.active.as_ref()?;
        self.accounts().iter().find(|a| &a.uid == uid)
    }

    pub fn watches(&self) -> Vec<Watch> {
        let (Some(d), Some(uid)) = (&self.data, &self.active) else {
            return Vec::new();
        };
        d.watches
            .iter()
            .filter(|w| &w.uid == uid)
            .cloned()
            .collect()
    }

    pub fn watching(&self, region: &str, sg_id: &str) -> bool {
        self.watches()
            .iter()
            .any(|w| w.region == region && w.sg_id == sg_id)
    }

    fn reset_views(&mut self) {
        self.epoch += 1;
        self.regions = Load::Idle;
        self.groups = Load::Idle;
        self.detail = Load::Idle;
        self.instances = Load::Idle;
        self.selected = None;
        self.region.clear();
        self.result = None;
        self.status = Status::default();
        self.notified.clear();
    }

    /// 登录某个云账号并读取它的区域
    pub fn login(&mut self, uid: &str) {
        if !self.accounts().iter().any(|a| a.uid == uid) {
            return;
        }
        self.active = Some(uid.to_string());
        self.reset_views();
        self.sync();
        self.load_regions();
    }

    pub fn logout(&mut self) {
        self.active = None;
        self.reset_views();
        self.sync();
    }

    /// 验证后添加账号
    pub fn add_account(&mut self, provider: Provider, name: String, id: String, secret: String) {
        let (id, secret) = (id.trim().to_string(), secret.trim().to_string());
        let account = Account {
            uid: uuid::Uuid::new_v4().to_string(),
            provider,
            name: clean_name(&name, &id),
            id,
            secret,
        };
        if self
            .accounts()
            .iter()
            .any(|a| a.provider == provider && a.id == account.id)
        {
            self.fail(tr("该云厂商下已有相同的 Access Key，请使用编辑修改"));
            return;
        }
        let probe = account.clone();
        self.run(
            "account:save",
            async move {
                probe.cloud(true)?.verify().await?;
                Ok(())
            },
            move |h, ()| {
                let uid = account.uid.clone();
                if let Some(d) = &mut h.data {
                    d.accounts.push(account);
                }
                h.touch();
                h.login(&uid);
                tr("云账号已添加").into()
            },
        );
    }

    /// 修改账号：名称必填；Access Key 或 Secret 留空表示不修改，修改时会重新验证
    pub fn update_account(&mut self, uid: &str, name: String, id: String, secret: String) {
        let Some(current) = self.accounts().iter().find(|a| a.uid == uid).cloned() else {
            return;
        };
        let pick = |new: String, old: &str| {
            Some(new.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| old.to_string())
        };
        let next = Account {
            id: pick(id, &current.id),
            secret: pick(secret, &current.secret),
            name: clean_name(&name, &current.id),
            ..current.clone()
        };
        if self
            .accounts()
            .iter()
            .any(|a| a.uid != uid && a.provider == next.provider && a.id == next.id)
        {
            self.fail(tr("该云厂商下已有相同的 Access Key"));
            return;
        }
        let changed = next.id != current.id || next.secret != current.secret;
        let probe = next.clone();
        self.run(
            "account:save",
            async move {
                if changed {
                    probe.cloud(true)?.verify().await?;
                }
                Ok(())
            },
            move |h, ()| {
                if let Some(d) = &mut h.data {
                    if let Some(a) = d.accounts.iter_mut().find(|a| a.uid == next.uid) {
                        *a = next;
                    }
                }
                h.touch();
                tr("云账号已更新").into()
            },
        );
    }

    pub fn remove_account(&mut self, uid: &str) {
        if let Some(d) = &mut self.data {
            d.accounts.retain(|a| a.uid != uid);
            d.watches.retain(|w| w.uid != uid);
            d.links.retain(|l| l.uid != uid);
        }
        if self.active.as_deref() == Some(uid) {
            self.logout();
        }
        self.touch();
    }

    // ---------- 读取 ----------

    fn cloud(&self) -> Result<Cloud, String> {
        self.account()
            .ok_or_else(|| tr("请先选择云账号").to_string())?
            .cloud(true)
    }

    fn load_with<T: Send + 'static>(
        &mut self,
        fut: impl Future<Output = Result<T, String>> + Send + 'static,
        store: impl FnOnce(&mut Hub, Load<T>) + Send + 'static,
    ) {
        let epoch = self.epoch;
        self.handle.spawn({
            let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
            async move {
                let loaded = match fut.await {
                    Ok(v) => Load::Ready(v),
                    Err(e) => Load::Failed(e),
                };
                let _ = tx.send(Box::new(move |h: &mut Hub| {
                    if h.epoch == epoch {
                        store(h, loaded);
                    }
                }));
                ctx.request_repaint();
            }
        });
    }

    pub fn load_regions(&mut self) {
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => {
                self.regions = Load::Failed(e);
                return;
            }
        };
        self.regions = Load::Loading;
        self.load_with(async move { cloud.regions().await }, |h, regions| {
            if let Load::Ready(list) = &regions {
                if !list.iter().any(|r| r.id == h.region) {
                    let default = h.account().map(|a| a.provider.default_region());
                    h.region = list
                        .iter()
                        .find(|r| Some(r.id.as_str()) == default)
                        .or(list.first())
                        .map(|r| r.id.clone())
                        .unwrap_or_default();
                }
            }
            let ready = matches!(regions, Load::Ready(_));
            h.regions = regions;
            if ready {
                h.reload();
                h.follow();
            }
        });
    }

    /// 告知当前连接的服务器；已有关联时直接进入它的云账号、区域与安全组
    pub fn set_server(&mut self, host: Option<String>) {
        if self.server == host {
            return;
        }
        self.server = host.clone();
        let link = host.and_then(|host| {
            self.data
                .as_ref()?
                .links
                .iter()
                .find(|l| l.host == host)
                .cloned()
        });
        if let Some(link) = link {
            self.pending = Some(link);
            self.follow();
        }
    }

    /// 沿着关联一步步走：登录账号 → 切换区域 → 读取云主机
    fn follow(&mut self) {
        let Some(link) = self.pending.clone() else {
            return;
        };
        if self.active.as_deref() != Some(link.uid.as_str()) {
            // 登录后读到区域列表会再回到这里
            if self.accounts().iter().any(|a| a.uid == link.uid) {
                self.login(&link.uid);
            } else {
                self.pending = None;
            }
            return;
        }
        let Load::Ready(list) = &self.regions else {
            return;
        };
        if !list.iter().any(|r| r.id == link.region) {
            self.pending = None;
            return;
        }
        self.set_region(link.region);
        self.load_instances();
    }

    /// 读到云主机后：服务器地址命中云主机 IP 就保存关联；正在跟随关联时选中它的安全组
    fn instances_loaded(&mut self, list: &[Instance]) {
        if let (Some(host), Some(uid)) = (self.server.clone(), self.active.clone()) {
            let hit = list.iter().find(|i| {
                i.public_ips
                    .iter()
                    .chain(&i.private_ips)
                    .any(|ip| *ip == host)
            });
            if let (Some(i), Some(d)) = (hit, &mut self.data) {
                let link = Link {
                    host: host.clone(),
                    uid,
                    region: self.region.clone(),
                    instance_id: i.id.clone(),
                };
                if !d.links.contains(&link) {
                    d.links.retain(|l| l.host != host);
                    d.links.push(link);
                    self.touch();
                    let name = if i.name.is_empty() { &i.id } else { &i.name };
                    self.note(
                        Level::Success,
                        tf!(
                            "已关联服务器 {} 与云主机 {}，下次直接进入它的安全组",
                            host,
                            name
                        ),
                    );
                    // 刚命中就直接进入它的安全组规则
                    if let Some(id) = i.group_ids.first().cloned() {
                        self.goto_groups = true;
                        self.select(&id);
                    }
                }
            }
        }
        if let Some(link) = self.pending.take() {
            let group = list
                .iter()
                .find(|i| i.id == link.instance_id)
                .and_then(|i| i.group_ids.first().cloned());
            if let Some(id) = group {
                self.goto_groups = true;
                self.select(&id);
            }
        }
    }

    /// 切换区域
    pub fn set_region(&mut self, region: String) {
        if self.region == region {
            return;
        }
        self.region = region;
        self.epoch += 1;
        self.selected = None;
        self.detail = Load::Idle;
        self.reload();
    }

    /// 重新读取当前区域的安全组与云主机
    pub fn reload(&mut self) {
        self.groups = Load::Idle;
        self.instances = Load::Idle;
    }

    pub fn load_groups(&mut self) {
        let region = self.region.clone();
        let cloud = match self.cloud() {
            Ok(c) if !region.is_empty() => c,
            _ => return,
        };
        self.groups = Load::Loading;
        self.load_with(async move { cloud.groups(&region).await }, |h, groups| {
            h.groups = groups
        });
    }

    pub fn load_instances(&mut self) {
        let region = self.region.clone();
        let cloud = match self.cloud() {
            Ok(c) if !region.is_empty() => c,
            _ => return,
        };
        self.instances = Load::Loading;
        self.load_with(
            async move { cloud.instances(&region).await },
            |h, mut instances| {
                if let Load::Ready(list) = &mut instances {
                    // 同一个安全组只保留一次
                    for i in list.iter_mut() {
                        let mut seen = HashSet::new();
                        i.group_ids.retain(|id| seen.insert(id.clone()));
                    }
                    h.instances_loaded(list);
                }
                h.instances = instances;
            },
        );
    }

    /// 选中安全组并读取它的规则
    pub fn select(&mut self, id: &str) {
        self.selected = Some(id.to_string());
        self.load_detail();
    }

    pub fn load_detail(&mut self) {
        let (region, Some(id)) = (self.region.clone(), self.selected.clone()) else {
            return;
        };
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => {
                self.detail = Load::Failed(e);
                return;
            }
        };
        self.detail = Load::Loading;
        self.load_with(
            async move { cloud.detail(&region, &id).await },
            |h, detail| h.detail = detail,
        );
    }

    // ---------- 修改 ----------

    fn note(&mut self, level: Level, text: String) {
        self.notes.push(Note { level, text });
    }

    fn fail(&mut self, text: &str) {
        self.result = Some((Level::Error, text.to_string()));
    }

    /// 执行一次修改类操作：期间禁用同名按钮，完成后提示结果
    fn run<T: Send + 'static>(
        &mut self,
        key: &str,
        fut: impl Future<Output = Result<T, String>> + Send + 'static,
        done: impl FnOnce(&mut Hub, T) -> String + Send + 'static,
    ) {
        let key = key.to_string();
        self.busy.insert(key.clone());
        self.result = None;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.handle.spawn(async move {
            let outcome = fut.await;
            let _ = tx.send(Box::new(move |h: &mut Hub| {
                h.busy.remove(&key);
                match outcome {
                    Ok(v) => {
                        let text = done(h, v);
                        h.result = Some((Level::Success, text.clone()));
                        h.note(Level::Success, text);
                    }
                    Err(e) => {
                        h.result = Some((Level::Error, e.clone()));
                        h.note(Level::Error, e);
                    }
                }
            }));
            ctx.request_repaint();
        });
    }

    pub fn create_group(&mut self, name: String, description: String, vpc_id: String) {
        let (region, name) = (self.region.clone(), name.trim().to_string());
        if name.is_empty() {
            self.fail(tr("请填写安全组名称"));
            return;
        }
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        self.run(
            "group:create",
            async move {
                cloud
                    .create_group(&region, &name, description.trim(), vpc_id.trim())
                    .await
            },
            |h, id| {
                h.groups = Load::Idle;
                h.select(&id);
                tr("安全组已创建").into()
            },
        );
    }

    pub fn delete_group(&mut self, id: String) {
        let region = self.region.clone();
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        let removed = id.clone();
        self.run(
            "group:delete",
            async move { cloud.delete_group(&region, &id).await },
            move |h, ()| {
                if h.selected.as_deref() == Some(removed.as_str()) {
                    h.selected = None;
                    h.detail = Load::Idle;
                }
                h.groups = Load::Idle;
                if let (Some(d), Some(uid)) = (&mut h.data, h.active.clone()) {
                    let region = h.region.clone();
                    d.watches
                        .retain(|w| !(w.uid == uid && w.region == region && w.sg_id == removed));
                }
                h.touch();
                tr("安全组已删除").into()
            },
        );
    }

    pub fn add_rule(&mut self, rule: Rule) {
        let (region, Some(id)) = (self.region.clone(), self.selected.clone()) else {
            return;
        };
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        self.run(
            "rule:add",
            async move { cloud.add_rule(&region, &id, &rule).await },
            |h, ()| {
                h.load_detail();
                h.check_now();
                tr("规则已添加").into()
            },
        );
    }

    pub fn revoke_rule(&mut self, rule: Rule) {
        let (region, Some(id)) = (self.region.clone(), self.selected.clone()) else {
            return;
        };
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        self.run(
            "rule:revoke",
            async move { cloud.revoke_rule(&region, &id, &rule).await },
            |h, ()| {
                h.load_detail();
                h.check_now();
                tr("规则已删除").into()
            },
        );
    }

    /// 替换云主机绑定的安全组
    pub fn set_instance_groups(&mut self, instance: String, group_ids: Vec<String>) {
        let region = self.region.clone();
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        self.run(
            "instance:groups",
            async move {
                cloud
                    .set_instance_groups(&region, &instance, &group_ids)
                    .await
            },
            |h, ()| {
                h.instances = Load::Idle;
                tr("云主机的安全组已更新").into()
            },
        );
    }

    // ---------- IP 守护 ----------

    pub fn set_watch(&mut self, region: String, sg_id: String, name: String, enabled: bool) {
        let (Some(uid), Some(d)) = (self.active.clone(), &mut self.data) else {
            return;
        };
        d.watches
            .retain(|w| !(w.uid == uid && w.region == region && w.sg_id == sg_id));
        if enabled {
            d.watches.push(Watch {
                uid,
                region,
                sg_id,
                name,
            });
        }
        self.touch();
    }

    /// 检测本机公网 IP（直连，不走代理）
    pub fn detect_local_ip(&mut self) {
        if self.detecting {
            return;
        }
        self.detecting = true;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.handle.spawn(async move {
            let result = match guard::build_client(false) {
                Ok(http) => guard::detect_ip(&http).await.map(|ip| ip.to_string()),
                Err(e) => Err(e),
            }
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Box::new(move |h: &mut Hub| {
                h.detecting = false;
                h.local_ip = Some(result);
            }));
            ctx.request_repaint();
        });
    }

    /// 立即检测一次
    pub fn check_now(&mut self) {
        self.wake.notify_one();
    }

    fn watched(&self, region: &str, sg_id: &str) -> Option<Watch> {
        self.watches()
            .into_iter()
            .find(|w| w.region == region && w.sg_id == sg_id)
    }

    /// 一键替换：放行当前公网 IP 的 22 端口，撤销本软件创建的旧规则
    pub fn fix_ip(&mut self, region: &str, sg_id: &str) {
        let Some(watch) = self.watched(region, sg_id) else {
            return self.fail(tr("该安全组未启用 IP 守护"));
        };
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        let key = format!("fix:{sg_id}");
        self.run(
            &key,
            async move {
                let http = guard::build_client(false).map_err(|e| format!("{e:#}"))?;
                guard::fix_ip(&cloud, &watch, &http)
                    .await
                    .map_err(|e| format!("{e:#}"))
            },
            |h, cidr| {
                h.load_detail();
                h.check_now();
                tf!("已放行 {} 的 22 端口", cidr)
            },
        );
    }

    /// 放行代理出口 IP 的 22 端口，对所有已开启守护的安全组生效
    pub fn allow_proxy_ip(&mut self) {
        let watches = self.watches();
        let cloud = match self.cloud() {
            Ok(c) => c,
            Err(e) => return self.fail(&e),
        };
        self.run(
            "proxy:allow",
            async move {
                let http = guard::build_client(true).map_err(|e| format!("{e:#}"))?;
                guard::allow_proxy_ip(&cloud, &watches, &http)
                    .await
                    .map_err(|e| format!("{e:#}"))
            },
            |h, (ip, results)| {
                h.load_detail();
                h.check_now();
                let failed: Vec<String> = results
                    .iter()
                    .filter_map(|(name, r)| r.as_ref().err().map(|e| format!("{name}：{e:#}")))
                    .collect();
                if failed.is_empty() {
                    tf!("已放行代理出口 {} 的 22 端口", ip)
                } else {
                    tf!("部分安全组放行失败：{}", failed.join("；"))
                }
            },
        );
    }

    /// 后台定时检测：本机公网 IP 是否已在守护的安全组中放行 22 端口
    fn start_guard(&self) {
        let (shared, wake) = (self.shared.clone(), self.wake.clone());
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.handle.spawn(async move {
            loop {
                let (account, watches) = {
                    let s = shared.lock().unwrap();
                    (s.account.clone(), s.watches.clone())
                };
                let status = match (account, watches.is_empty()) {
                    (Some(a), false) => match (a.cloud(true), guard::build_client(false)) {
                        (Ok(cloud), Ok(ip)) => guard::check(&cloud, &watches, &ip).await,
                        _ => Status::default(),
                    },
                    _ => Status::default(),
                };
                let sent = tx.send(Box::new(move |h: &mut Hub| h.guard_done(status)));
                if sent.is_err() {
                    return;
                }
                ctx.request_repaint();
                tokio::select! {
                    _ = tokio::time::sleep(INTERVAL) => {}
                    _ = wake.notified() => {}
                }
            }
        });
    }

    /// 新出现的未放行立即提醒，持续未处理则每 10 分钟再提醒一次
    fn guard_done(&mut self, status: Status) {
        // 账号已切换时，旧结果里的安全组不再属于当前账号
        let current: Vec<Watch> = self.watches();
        let valid = |i: &Item| current.contains(&i.watch);
        let mut status = status;
        status.items.retain(valid);
        let ip = status.ip.clone().unwrap_or_default();
        let now = Instant::now();
        let mut keys = HashSet::new();
        let mut fresh = false;
        for item in status.items.iter().filter(|i| i.state == State::Missing) {
            let key = format!("{}:{ip}", item.watch.sg_id);
            let due = self
                .notified
                .get(&key)
                .is_none_or(|t| now.duration_since(*t) >= RENOTIFY);
            if due {
                self.notified.insert(key.clone(), now);
                fresh = true;
            }
            keys.insert(key);
        }
        self.notified.retain(|k, _| keys.contains(k));
        if fresh {
            if let Some(text) = guard::missing_message(&status) {
                self.note(Level::Warning, text);
            }
        }
        self.status = status;
    }

    /// 处理后台任务送回的结果
    pub fn poll(&mut self) {
        let applies: Vec<Apply> = self.rx.try_iter().collect();
        for apply in applies {
            apply(self);
        }
    }
}

fn clean_name(name: &str, fallback: &str) -> String {
    let n: String = name.trim().chars().take(40).collect();
    if n.is_empty() {
        fallback.to_string()
    } else {
        n
    }
}
