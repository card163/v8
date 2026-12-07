use super::widgets::{self, DialogResult, DialogSpec};
use super::Modal;
use crate::app::{Confirm, Intent, Session, Slot};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Request, Response, Service};

const SYSTEM_DBS: [&str; 4] = ["mysql", "information_schema", "performance_schema", "sys"];
const SYSTEM_USERS: [&str; 6] = [
    "root",
    "mysql",
    "mysql.sys",
    "mysql.session",
    "mariadb.sys",
    "debian-sys-maint",
];

#[derive(Default, Clone, Copy, PartialEq)]
enum Tab {
    #[default]
    Databases,
    Users,
    Backups,
    Processes,
}

#[derive(Default)]
pub struct State {
    tab: Tab,
    filter: String,
    show_system: bool,
}

#[derive(Debug, Default)]
pub struct UserForm {
    user: String,
    host: String,
    password: String,
    reveal: bool,
}

impl UserForm {
    pub fn account(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

impl GrantForm {
    pub fn account(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

#[derive(Debug, Default)]
pub struct GrantForm {
    user: String,
    host: String,
    database: String,
    readonly: bool,
    revoke: bool,
}

fn slot(tab: Tab) -> Slot {
    match tab {
        Tab::Databases => Slot::Databases,
        Tab::Users => Slot::DbUsers,
        Tab::Backups => Slot::DbBackups,
        Tab::Processes => Slot::DbProcesses,
    }
}

pub fn refresh(s: &mut Session) {
    s.reload(slot(s.views.database.tab));
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    let tab = s.views.database.tab;
    let installed = s.service(Service::Mysql).is_none_or(|st| st.installed);
    widgets::header(ui, tr("数据库"), |ui| {
        if installed {
            let label = match tab {
                Tab::Databases => Some(tr("新建数据库")),
                Tab::Users => Some(tr("新建用户")),
                _ => None,
            };
            if label.is_some_and(|text| widgets::primary(ui, text, true)) {
                if tab == Tab::Users {
                    s.open_modal(Modal::NewDbUser(UserForm {
                        host: "localhost".into(),
                        ..Default::default()
                    }));
                } else {
                    s.open_modal(Modal::NewDatabase(String::new()));
                }
            }
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
        widgets::search(ui, &mut s.views.database.filter, tr("筛选"));
    });
    if super::not_installed(s, ui, Service::Mysql) {
        return;
    }
    super::service_strip(s, ui, Service::Mysql);
    let items = [
        (Tab::Databases, tr("数据库")),
        (Tab::Users, tr("用户")),
        (Tab::Backups, tr("备份")),
        (Tab::Processes, tr("进程")),
    ];
    if widgets::tabs(ui, &mut s.views.database.tab, &items) {
        s.views.database.filter.clear();
        refresh(s);
    }
    let tab = s.views.database.tab;
    if widgets::pending(s, ui, slot(tab)) {
        return;
    }
    let Some(Response::Table(data)) = s.data.get(&slot(tab)).cloned() else {
        return;
    };
    if tab == Tab::Databases {
        ui.checkbox(&mut s.views.database.show_system, tr("显示系统库"));
    }
    let filter = s.views.database.filter.clone();
    let show_system = s.views.database.show_system;
    let rows: Vec<Vec<String>> = data
        .rows
        .iter()
        .filter(|r| widgets::matches(&filter, r))
        .filter(|r| tab != Tab::Databases || show_system || !SYSTEM_DBS.contains(&r[0].as_str()))
        .cloned()
        .collect();
    if rows.is_empty() {
        empty(
            s,
            ui,
            tab,
            !data.rows.is_empty() && !filter.trim().is_empty(),
        );
        return;
    }
    match tab {
        Tab::Databases => databases(s, ui, &rows),
        Tab::Users => users(s, ui, &rows),
        Tab::Backups => backups(s, ui, &rows),
        Tab::Processes => processes(ui, &data.columns, &rows),
    }
}

fn empty(s: &mut Session, ui: &mut Ui, tab: Tab, filtered: bool) {
    if filtered {
        widgets::empty(ui, tr("没有匹配的结果"), tr("换一个关键词试试。"), None);
        return;
    }
    match tab {
        Tab::Databases => {
            if widgets::empty(ui, tr("还没有业务数据库"), "", Some(tr("新建数据库"))) {
                s.open_modal(Modal::NewDatabase(String::new()));
            }
        }
        Tab::Users => {
            widgets::empty(ui, tr("没有数据库用户"), "", None);
        }
        Tab::Backups => {
            widgets::empty(
                ui,
                tr("还没有备份"),
                tr("在“数据库”页签中点击某个库的“备份”即可生成。"),
                None,
            );
        }
        Tab::Processes => {
            widgets::empty(ui, tr("没有进行中的查询"), "", None);
        }
    }
}

fn databases(s: &mut Session, ui: &mut Ui, rows: &[Vec<String>]) {
    let columns = [
        (tr("名称"), Column::remainder().at_least(180.0).clip(true)),
        (tr("表数量"), widgets::exact(90.0)),
        (tr("大小 (MB)"), widgets::exact(100.0)),
        ("", widgets::exact(160.0)),
    ];
    widgets::table(ui, "dbs", &columns, rows.len(), |ui, i, col| {
        let row = &rows[i];
        if col < 3 {
            widgets::cell(ui, row.get(col).map_or("", String::as_str));
            return;
        }
        let name = row[0].clone();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if SYSTEM_DBS.contains(&name.as_str()) {
                widgets::muted(ui, tr("系统库"));
                return;
            }
            let target = format!("db:{name}");
            if s.busy(&target) {
                ui.spinner();
                return;
            }
            if !widgets::row_hot(ui) {
                return;
            }
            ui.menu_button(tr("更多"), |ui| {
                if widgets::menu_danger(ui, tr("删除数据库…")) {
                    let intent = Intent::Send {
                        request: Request::DbDrop { name: name.clone() },
                        target: target.clone(),
                        refresh: vec![Slot::Databases],
                    };
                    let body = tf!(
                        "数据库 {} 及其中的全部数据将永久删除。建议先做一次备份。",
                        name
                    );
                    s.confirm = Some(
                        Confirm::new(tr("删除数据库？"), body, tr("删除数据库"), intent)
                            .require(name.clone()),
                    );
                    ui.close();
                }
            });
            if widgets::button(ui, tr("备份")) {
                // 备份大库要花不少时间和磁盘空间，先确认，防止误点
                let intent = Intent::Send {
                    request: Request::DbBackup { name: name.clone() },
                    target: target.clone(),
                    refresh: vec![Slot::DbBackups],
                };
                let body = tf!(
                    "将导出数据库 {} 并压缩保存到服务器的备份目录。数据库较大时需要一些时间和磁盘空间，导出期间数据库的读取负载会增加。",
                    name
                );
                s.confirm = Some(Confirm::new(
                    tf!("备份数据库 {}？", name),
                    body,
                    tr("开始备份"),
                    intent,
                ));
            }
        });
    });
}

fn users(s: &mut Session, ui: &mut Ui, rows: &[Vec<String>]) {
    let columns = [
        (tr("用户"), Column::remainder().at_least(160.0).clip(true)),
        (tr("允许来源主机"), Column::initial(200.0).clip(true)),
        ("", widgets::exact(200.0)),
    ];
    widgets::table(ui, "users", &columns, rows.len(), |ui, i, col| {
        let row = &rows[i];
        if col < 2 {
            widgets::cell(ui, row.get(col).map_or("", String::as_str));
            return;
        }
        let user = row[0].clone();
        let host = row.get(1).cloned().unwrap_or_default();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if SYSTEM_USERS.contains(&user.as_str()) {
                widgets::muted(ui, tr("系统账号"));
                return;
            }
            if !widgets::row_hot(ui) {
                return;
            }
            ui.menu_button(tr("更多"), |ui| {
                if widgets::button(ui, tr("修改密码…")) {
                    s.open_modal(Modal::DbPassword(UserForm {
                        user: user.clone(),
                        host: host.clone(),
                        ..Default::default()
                    }));
                    ui.close();
                }
                if widgets::menu_danger(ui, tr("删除用户…")) {
                    let intent = Intent::Send {
                        request: Request::DbUserDrop {
                            user: user.clone(),
                            host: host.clone(),
                        },
                        target: format!("user:{user}@{host}"),
                        refresh: vec![Slot::DbUsers],
                    };
                    s.confirm = Some(Confirm::new(
                        tr("删除数据库用户？"),
                        tf!("使用 {}@{} 连接的应用将无法访问数据库。", user, host),
                        tr("删除用户"),
                        intent,
                    ));
                    ui.close();
                }
            });
            if widgets::button(ui, tr("管理权限")) {
                s.load(Slot::Databases);
                s.open_modal(Modal::DbGrant(GrantForm {
                    user: user.clone(),
                    host: host.clone(),
                    ..Default::default()
                }));
            }
        });
    });
}

fn backups(s: &mut Session, ui: &mut Ui, rows: &[Vec<String>]) {
    let columns = [
        (
            tr("备份文件"),
            Column::remainder().at_least(260.0).clip(true),
        ),
        (tr("大小 (MB)"), widgets::exact(100.0)),
        ("", widgets::exact(160.0)),
    ];
    widgets::table(ui, "backups", &columns, rows.len(), |ui, i, col| {
        let row = &rows[i];
        if col < 2 {
            widgets::cell(ui, row.get(col).map_or("", String::as_str));
            return;
        }
        let file = row[0].clone();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let target = format!("backup:{file}");
            if s.busy(&target) {
                ui.spinner();
                return;
            }
            if !widgets::row_hot(ui) {
                return;
            }
            ui.menu_button(tr("更多"), |ui| {
                if widgets::menu_danger(ui, tr("删除备份…")) {
                    let intent = Intent::Send {
                        request: Request::DbBackupDelete { file: file.clone() },
                        target: target.clone(),
                        refresh: vec![Slot::DbBackups],
                    };
                    s.confirm = Some(Confirm::new(
                        tr("删除备份？"),
                        tf!("{} 删除后无法找回。", file),
                        tr("删除备份"),
                        intent,
                    ));
                    ui.close();
                }
            });
            if widgets::button(ui, tr("恢复…")) {
                // 文件名格式为 `库名-日期-时间-随机.sql.gz`
                let database = file.rsplitn(4, '-').last().unwrap_or(&file).to_string();
                let intent = Intent::Send {
                    request: Request::DbRestore { file: file.clone() },
                    target: target.clone(),
                    refresh: vec![Slot::Databases],
                };
                let body = tf!(
                    "将用 {} 覆盖数据库 {}。备份之后写入的数据会丢失。",
                    file,
                    database
                );
                s.confirm = Some(
                    Confirm::new(tr("恢复数据库？"), body, tr("覆盖并恢复"), intent)
                        .require(database),
                );
            }
        });
    });
}

fn processes(ui: &mut Ui, titles: &[String], rows: &[Vec<String>]) {
    let widths = [60.0, 100.0, 130.0, 100.0, 90.0, 70.0, 130.0];
    let columns: Vec<(&str, Column)> = titles
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let column = widths.get(i).map_or_else(
                || Column::remainder().at_least(220.0),
                |w| Column::initial(*w),
            );
            (t.as_str(), column.clip(true))
        })
        .collect();
    widgets::table(ui, "processes", &columns, rows.len(), |ui, i, col| {
        let text = rows[i].get(col).map_or("", String::as_str);
        widgets::cell(ui, if text == "NULL" { "—" } else { text });
    });
}

pub fn new_database(s: &mut Session, ui: &mut Ui, name: &mut String) -> bool {
    let spec = DialogSpec {
        title: tr("新建数据库"),
        verb: tr("创建数据库"),
        busy: s.submitting(),
        blocked: name.trim().is_empty().then_some(tr("请填写数据库名")),
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("数据库名"), name, "shop");
        widgets::muted(
            ui,
            tr("只能使用字母、数字、下划线和短横线。字符集为 utf8mb4。"),
        );
    });
    if result == DialogResult::Submit {
        let name = name.trim().to_string();
        s.submit(Request::DbCreate { name }, vec![Slot::Databases]);
    }
    result != DialogResult::Close
}

/// 20 位随机密码，字符集大小为 64，不存在取模偏差
fn random_password() -> Option<String> {
    const SET: &[u8; 64] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_.+=@%";
    let mut bytes = [0u8; 20];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .ok()?;
    Some(
        bytes
            .iter()
            .map(|b| SET[usize::from(*b) % SET.len()] as char)
            .collect(),
    )
}

fn password_input(ui: &mut Ui, f: &mut UserForm) {
    widgets::password(ui, tr("密码"), &mut f.password, f.reveal);
    ui.horizontal(|ui| {
        if widgets::button(ui, tr("生成强密码")) {
            if let Some(p) = random_password() {
                f.password = p;
                f.reveal = true;
            }
        }
        if !f.password.is_empty() {
            if widgets::button(ui, tr("复制密码")) {
                ui.ctx().copy_text(f.password.clone());
            }
            ui.checkbox(&mut f.reveal, tr("显示"));
        }
    });
}

pub fn new_user(s: &mut Session, ui: &mut Ui, f: &mut UserForm) -> bool {
    let blocked = if f.user.trim().is_empty() {
        Some(tr("请填写用户名"))
    } else if f.password.is_empty() {
        Some(tr("请填写密码"))
    } else {
        None
    };
    let spec = DialogSpec {
        title: tr("新建数据库用户"),
        verb: tr("创建用户"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("用户名"), &mut f.user, "app");
        widgets::field(ui, tr("允许来源主机"), &mut f.host, "localhost");
        widgets::muted(ui, tr("% 表示任意主机。"));
        password_input(ui, f);
        widgets::muted(ui, tr("密码创建后无法再次查看，请先复制保存。"));
    });
    if result == DialogResult::Submit {
        let host = match f.host.trim() {
            "" => "localhost",
            h => h,
        };
        let request = Request::DbUserCreate {
            user: f.user.trim().to_string(),
            host: host.to_string(),
            password: f.password.clone(),
        };
        s.submit(request, vec![Slot::DbUsers]);
    }
    result != DialogResult::Close
}

pub fn change_password(s: &mut Session, ui: &mut Ui, f: &mut UserForm) -> bool {
    let title = tf!("修改 {}@{} 的密码", f.user, f.host);
    let spec = DialogSpec {
        title: &title,
        verb: tr("修改密码"),
        busy: s.submitting(),
        blocked: f.password.is_empty().then_some(tr("请填写新密码")),
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        password_input(ui, f);
        widgets::muted(ui, tr("修改后，使用旧密码的应用需要同步更新配置。"));
    });
    if result == DialogResult::Submit {
        let request = Request::DbUserPassword {
            user: f.user.clone(),
            host: f.host.clone(),
            password: f.password.clone(),
        };
        s.submit(request, vec![]);
    }
    result != DialogResult::Close
}

pub fn grant(s: &mut Session, ui: &mut Ui, f: &mut GrantForm) -> bool {
    let databases: Vec<String> = match s.data.get(&Slot::Databases) {
        Some(Response::Table(t)) => t
            .rows
            .iter()
            .filter_map(|r| r.first().cloned())
            .filter(|n| !SYSTEM_DBS.contains(&n.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    let title = tf!("管理 {}@{} 的权限", f.user, f.host);
    let spec = DialogSpec {
        title: &title,
        verb: if f.revoke {
            tr("撤销权限")
        } else {
            tr("授予权限")
        },
        busy: s.submitting(),
        blocked: f.database.is_empty().then_some(tr("请选择数据库")),
        error: s.pane_error.as_deref(),
    };
    let loading = s.loading(Slot::Databases);
    let result = widgets::dialog(ui, spec, |ui| {
        ui.label(tr("数据库"));
        let selected = if f.database.is_empty() {
            tr("请选择")
        } else {
            &f.database
        };
        egui::ComboBox::from_id_salt("grant_db")
            .selected_text(selected.to_string())
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for d in &databases {
                    ui.selectable_value(&mut f.database, d.clone(), d);
                }
            });
        if databases.is_empty() {
            widgets::muted(
                ui,
                if loading {
                    tr("正在读取数据库列表…")
                } else {
                    tr("还没有业务数据库，请先新建。")
                },
            );
        }
        ui.label(tr("操作"));
        ui.radio_value(&mut f.revoke, false, tr("授予访问权限"));
        ui.radio_value(&mut f.revoke, true, tr("撤销全部权限"));
        if !f.revoke {
            ui.checkbox(&mut f.readonly, tr("只读（仅查询）"));
        }
    });
    if result == DialogResult::Submit {
        let (user, host, database) = (f.user.clone(), f.host.clone(), f.database.clone());
        let request = if f.revoke {
            Request::DbRevoke {
                user,
                host,
                database,
            }
        } else {
            Request::DbGrant {
                user,
                host,
                database,
                readonly: f.readonly,
            }
        };
        s.submit(request, vec![]);
    }
    result != DialogResult::Close
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_passwords() {
        let a = random_password().unwrap();
        assert_eq!(a.len(), 20);
        assert_ne!(a, random_password().unwrap());
    }
}
