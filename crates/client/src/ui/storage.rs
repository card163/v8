//! 对象存储：把阿里云 OSS、腾讯云 COS、华为云 OBS 的存储桶挂载成服务器目录，
//! 并可一键设为数据库备份目录。入口在文件管理页右上角。

use super::widgets::{self, DialogResult, DialogSpec, Tone};
use super::{dock, files, Modal};
use crate::app::{Confirm, Intent, Page, Session, Slot};
use eframe::egui::{self, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Request, Response, StorageProvider, StorageRemote, StorageSpec, StorageStatus};

/// 提交存储操作时使用的目标标识
pub const TARGET: &str = "storage:op";

#[derive(Debug)]
pub struct StorageForm {
    /// 新建时为空
    id: String,
    provider: StorageProvider,
    name: String,
    region: String,
    endpoint: String,
    bucket: String,
    prefix: String,
    mount_path: String,
    /// 挂载目录是否被手动改过；没改过就跟着名称变化
    mount_touched: bool,
    access_key: String,
    secret_key: String,
    /// 修改时显示的已保存密钥尾号
    key_hint: String,
    reveal: bool,
}

impl StorageForm {
    pub fn new(provider: StorageProvider) -> Self {
        StorageForm {
            id: String::new(),
            provider,
            name: String::new(),
            region: provider.default_region().into(),
            endpoint: String::new(),
            bucket: String::new(),
            prefix: String::new(),
            mount_path: "/mnt/".into(),
            mount_touched: false,
            access_key: String::new(),
            secret_key: String::new(),
            key_hint: String::new(),
            reveal: false,
        }
    }

    pub fn edit(r: &StorageRemote) -> Self {
        StorageForm {
            id: r.id.clone(),
            provider: r.provider,
            name: r.name.clone(),
            region: r.region.clone(),
            endpoint: r.endpoint.clone(),
            bucket: r.bucket.clone(),
            prefix: r.prefix.clone(),
            mount_path: r.mount_path.clone(),
            mount_touched: true,
            access_key: String::new(),
            secret_key: String::new(),
            key_hint: r.access_key_hint.clone(),
            reveal: false,
        }
    }

    pub fn title(&self) -> String {
        if self.id.is_empty() {
            tf!("添加 {}", self.provider.label())
        } else {
            tf!("修改 {}", self.name)
        }
    }

    pub fn key(&self) -> String {
        if self.id.is_empty() {
            "storage:new".into()
        } else {
            format!("storage:{}", self.id)
        }
    }

    fn spec(&self) -> Result<StorageSpec, &'static str> {
        let editing = !self.id.is_empty();
        if self.name.trim().is_empty() {
            return Err(tr("请填写名称"));
        }
        if self.region.trim().is_empty() {
            return Err(tr("请填写区域"));
        }
        if self.bucket.trim().is_empty() {
            return Err(tr("请填写存储桶名称"));
        }
        if !self.mount_path.trim().starts_with('/') || self.mount_path.trim() == "/" {
            return Err(tr("挂载目录需为绝对路径，如 /mnt/oss"));
        }
        if !editing && (self.access_key.trim().is_empty() || self.secret_key.trim().is_empty()) {
            return Err(tr("请填写访问密钥"));
        }
        if editing && self.access_key.trim().is_empty() != self.secret_key.trim().is_empty() {
            return Err(tr("要更换密钥时需要同时填写 ID 和密钥"));
        }
        Ok(StorageSpec {
            id: self.id.clone(),
            name: self.name.trim().into(),
            provider: self.provider,
            region: self.region.trim().into(),
            endpoint: self.endpoint.trim().into(),
            bucket: self.bucket.trim().into(),
            prefix: self.prefix.trim().into(),
            mount_path: self.mount_path.trim().into(),
            access_key: self.access_key.trim().into(),
            secret_key: self.secret_key.trim().into(),
        })
    }
}

pub fn form(s: &mut Session, ui: &mut Ui, f: &mut StorageForm) -> bool {
    let title = f.title();
    let editing = !f.id.is_empty();
    let spec = DialogSpec {
        title: &title,
        verb: if editing { tr("保存") } else { tr("添加") },
        busy: s.submitting(),
        blocked: f.spec().err(),
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        let (id_label, secret_label) = f.provider.key_labels();
        let before = f.name.clone();
        widgets::field(ui, tr("名称"), &mut f.name, "oss-main");
        if !f.mount_touched && f.name != before {
            f.mount_path = format!("/mnt/{}", f.name.trim());
        }
        widgets::field(ui, tr("区域"), &mut f.region, f.provider.default_region());
        widgets::muted(ui, tf!("例如 {}", f.provider.default_region()));
        let default_endpoint = f.provider.endpoint(f.region.trim());
        widgets::field(ui, tr("接入点（可选）"), &mut f.endpoint, &default_endpoint);
        let tip = match f.provider {
            StorageProvider::AliyunOss => {
                tr("留空使用公网接入点；服务器与存储桶在同一地域时，改用内网接入点（oss-区域-internal.aliyuncs.com）不收流量费。")
            }
            StorageProvider::TencentCos => {
                tr("留空使用公网接入点；同地域的腾讯云服务器走内网访问不收流量费。")
            }
            StorageProvider::HuaweiObs => tr("留空使用公网接入点。"),
        };
        widgets::muted(ui, tip);
        let hint = match f.provider {
            StorageProvider::TencentCos => "example-1250000000",
            _ => "my-bucket",
        };
        widgets::field(ui, tr("存储桶名称"), &mut f.bucket, hint);
        if f.provider == StorageProvider::TencentCos {
            widgets::muted(
                ui,
                tr("腾讯云的存储桶名称带有 APPID 后缀，请填写完整名称。"),
            );
        }
        widgets::field(ui, tr("子目录（可选）"), &mut f.prefix, "backups");
        widgets::muted(ui, tr("只挂载存储桶里的这个目录；留空挂载整个存储桶。"));
        ui.add_space(6.0);
        let before = f.mount_path.clone();
        widgets::field(ui, tr("挂载到服务器目录"), &mut f.mount_path, "/mnt/oss");
        if f.mount_path != before {
            f.mount_touched = true;
        }
        widgets::muted(
            ui,
            tr("需要是空目录，不存在时自动创建；只能包含字母、数字和 / . _ -"),
        );
        ui.add_space(6.0);
        let id_hint = if editing && !f.key_hint.is_empty() {
            tf!("已保存 {}，不改请留空", f.key_hint)
        } else {
            String::new()
        };
        widgets::field(ui, id_label, &mut f.access_key, &id_hint);
        let reveal = f.reveal;
        widgets::password(ui, secret_label, &mut f.secret_key, reveal);
        ui.checkbox(&mut f.reveal, tr("显示密钥"));
        widgets::muted(
            ui,
            tr("密钥用服务器本机密钥加密后保存（仅 root 可读），可防配置或备份被拷走，但防不了已取得 root 的人。建议使用只授予该存储桶读写权限的子账号密钥。"),
        );
    });
    if result == DialogResult::Submit {
        if let Ok(spec) = f.spec() {
            s.submit(Request::StorageSave(Box::new(spec)), vec![Slot::Storage]);
        }
    }
    result != DialogResult::Close
}

fn confirm(s: &mut Session, title: String, body: String, verb: &str, request: Request) {
    let intent = Intent::Send {
        request,
        target: TARGET.into(),
        refresh: vec![Slot::Storage, Slot::Settings],
    };
    s.confirm = Some(Confirm::new(title, body, verb, intent));
}

/// 右侧面板：存储列表
pub fn view(s: &mut Session, ui: &mut Ui) {
    dock::pane_title(ui, tr("对象存储"));
    if widgets::pending(s, ui, Slot::Storage) {
        return;
    }
    let Some(Response::Storage(status)) = s.data.get(&Slot::Storage).cloned() else {
        return;
    };
    let busy = s.busy(TARGET);
    ui.horizontal_wrapped(|ui| {
        ui.menu_button(tr("添加"), |ui| {
            for provider in StorageProvider::ALL {
                if widgets::button(ui, provider.label()) {
                    s.open_modal(Modal::Storage(Box::new(StorageForm::new(provider))));
                    ui.close();
                }
            }
        });
        if widgets::button(ui, tr("刷新")) {
            s.reload(Slot::Storage);
        }
        if busy {
            ui.spinner();
        }
    });
    ui.add_space(6.0);
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 12.0);
            environment(s, ui, &status, busy);
            if status.remotes.is_empty() {
                widgets::empty(
                    ui,
                    tr("还没有对象存储"),
                    tr("添加阿里云 OSS、腾讯云 COS 或华为云 OBS 后，可以把存储桶挂载成服务器目录，并一键用作数据库备份目录。"),
                    None,
                );
                return;
            }
            for r in &status.remotes {
                remote(s, ui, r, &status, busy);
                ui.add_space(8.0);
            }
        });
}

/// rclone 与 FUSE 的安装状态
fn environment(s: &mut Session, ui: &mut Ui, status: &StorageStatus, busy: bool) {
    if !status.rclone.is_empty() && status.fuse {
        widgets::muted(ui, tf!("已就绪：rclone {}", status.rclone));
        ui.add_space(4.0);
        return;
    }
    widgets::card(ui, |ui| {
        widgets::chip(ui, Tone::Warn, tr("需要先安装挂载组件"));
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(tr(
                "挂载需要服务器上有 rclone 和 FUSE。点击安装会用系统软件源安装 rclone 与 fuse3。",
            ))
            .wrap(),
        );
        ui.add_space(4.0);
        if widgets::primary(ui, tr("安装 rclone"), !busy) {
            s.act(Request::StorageInstall, TARGET, vec![Slot::Storage]);
        }
    });
    ui.add_space(8.0);
}

fn bucket_text(r: &StorageRemote) -> String {
    if r.prefix.is_empty() {
        r.bucket.clone()
    } else {
        format!("{}/{}", r.bucket, r.prefix)
    }
}

/// 在文件管理里打开挂载目录
fn open_dir(s: &mut Session, path: &str) {
    s.page = Page::Files;
    files::go(s, path.to_string());
}

/// 名称、状态与挂载信息（不含按钮，可整块响应双击）
fn info_lines(ui: &mut Ui, r: &StorageRemote) {
    ui.horizontal_wrapped(|ui| {
        widgets::section(ui, &r.name);
        widgets::chip(ui, Tone::Idle, r.provider.label());
        if r.mounted {
            widgets::chip(ui, Tone::Ok, tr("已挂载"));
        } else {
            widgets::chip(ui, Tone::Idle, tr("未挂载"));
        }
        if r.is_backup_dir {
            widgets::chip(ui, Tone::Ok, tr("备份目录"));
        }
    });
    widgets::muted(ui, tf!("存储桶 {}（{}）", bucket_text(r), r.region));
    widgets::muted(ui, tf!("挂载目录 {}", r.mount_path));
}

fn remote(s: &mut Session, ui: &mut Ui, r: &StorageRemote, status: &StorageStatus, busy: bool) {
    widgets::card(ui, |ui| {
        // 已挂载时双击这块信息区，直接在文件管理里打开挂载目录
        let info = ui.scope(|ui| info_lines(ui, r)).response.rect;
        if r.mounted {
            let id = ui.scope_id().with(("storage-open", &r.id));
            let response = ui
                .interact(info, id, egui::Sense::click())
                .on_hover_text(tr("双击打开目录"))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.double_clicked() {
                open_dir(s, &r.mount_path);
            }
        }
        ui.add_space(4.0);
        let bucket = bucket_text(r);
        ui.horizontal_wrapped(|ui| {
            let ready = !status.rclone.is_empty() && status.fuse && !busy;
            if r.mounted {
                if widgets::button(ui, tr("打开目录")) {
                    open_dir(s, &r.mount_path);
                }
                if widgets::button(ui, tr("卸载")) && !busy {
                    let body = if r.is_backup_dir {
                        tf!(
                            "{} 正被用作备份目录，卸载后数据库备份会暂停，直到重新挂载。",
                            r.mount_path
                        )
                    } else {
                        tf!("将卸载 {}，存储桶里的文件不受影响。", r.mount_path)
                    };
                    confirm(
                        s,
                        tf!("卸载 {}？", r.name),
                        body,
                        tr("卸载"),
                        Request::StorageUnmount { id: r.id.clone() },
                    );
                }
                if !r.is_backup_dir && widgets::primary(ui, tr("一键用作备份目录"), !busy) {
                    confirm(
                        s,
                        tf!("把 {} 设为备份目录？", r.name),
                        tf!(
                            "之后数据库的手动备份和计划备份都会直接写入 {}（即存储桶 {}）。原有备份仍在 {}，不会自动搬移。",
                            r.mount_path,
                            bucket,
                            status.backup_dir
                        ),
                        tr("设为备份目录"),
                        Request::StorageUseAsBackup { id: r.id.clone() },
                    );
                }
            } else if widgets::primary(ui, tr("挂载"), ready) {
                s.act(
                    Request::StorageMount { id: r.id.clone() },
                    TARGET,
                    vec![Slot::Storage],
                );
            }
            if widgets::button(ui, tr("测试连接")) && !busy {
                s.act(Request::StorageTest { id: r.id.clone() }, TARGET, vec![]);
            }
            if ui
                .add_enabled(!r.mounted, egui::Button::new(tr("编辑")))
                .on_disabled_hover_text(tr("请先卸载再修改"))
                .clicked()
            {
                s.open_modal(Modal::Storage(Box::new(StorageForm::edit(r))));
            }
            let delete = egui::Button::new(tr("删除"));
            if ui
                .add_enabled(!r.mounted && !r.is_backup_dir, delete)
                .on_disabled_hover_text(tr("请先卸载，并且不能是当前的备份目录"))
                .clicked()
            {
                confirm(
                    s,
                    tf!("删除 {}？", r.name),
                    tr("只删除这里保存的配置和密钥，存储桶里的文件不受影响。").into(),
                    tr("删除"),
                    Request::StorageDelete { id: r.id.clone() },
                );
            }
        });
    });
}
