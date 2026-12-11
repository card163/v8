//! 服务器拓扑：给已添加的服务器标注角色、环境，并描述它们之间的关系，
//! 让 AI 助手知道“哪台是网关、哪台是数据库、谁依赖谁”。
//!
//! 只保存在本机（`topology.json`），不上传到服务器。节点以 `用户名@地址` 标识，
//! 与已保存的服务器一一对应；服务器被删除后遗留的节点会被忽略。

use crate::profiles::{self, Profile};
use anyhow::{Context, Result};
use ops_client::i18n::tr;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 服务器角色：`(标识, 显示名, 给 AI 的说明)`
pub const ROLES: [(&str, &str, &str); 10] = [
    ("", "未设置", ""),
    ("gateway", "网关 / 负载均衡", "gateway / load balancer"),
    ("web", "Web 服务", "web server"),
    ("app", "应用服务", "application server"),
    ("db", "数据库", "database"),
    ("cache", "缓存 / 队列", "cache / message queue"),
    ("storage", "文件存储", "file storage"),
    ("bastion", "堡垒机", "bastion host"),
    ("monitor", "监控 / 日志", "monitoring / logging"),
    ("other", "其他", "other"),
];

/// 部署环境：`(标识, 显示名)`
pub const ENVS: [(&str, &str); 5] = [
    ("", "未设置"),
    ("prod", "生产"),
    ("staging", "预发"),
    ("test", "测试"),
    ("dev", "开发"),
];

/// 关系类型：`(标识, 显示名, 给 AI 的说明)`；方向都是 `from → to`
pub const KINDS: [(&str, &str, &str); 7] = [
    (
        "proxy",
        "反向代理到",
        "reverse-proxies / load-balances traffic to",
    ),
    ("depends", "依赖", "depends on"),
    ("replicate", "复制数据到", "replicates data to"),
    ("backup", "备份到", "backs up to"),
    ("monitor", "监控", "monitors"),
    (
        "access",
        "经由它访问",
        "reaches targets through (jump host)",
    ),
    ("other", "关联", "is related to"),
];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// `用户名@地址`
    pub key: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub env: String,
    /// 自由描述：跑什么服务、注意事项
    #[serde(default)]
    pub desc: String,
    /// AI 摸底或对话中记下的事实（Markdown 列表）
    #[serde(default)]
    pub facts: String,
    /// 在拓扑图里的位置（画布坐标）；`placed` 为假表示还没有排过
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub placed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub kind: String,
    /// 补充说明，如端口、协议
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Topology {
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub links: Vec<Link>,
    /// 整体说明：业务背景、变更约定等
    #[serde(default)]
    pub notes: String,
}

/// 服务器在拓扑里的标识
pub fn key(p: &Profile) -> String {
    format!("{}@{}", p.username, p.address)
}

/// 服务器的显示名称：设置了名称用名称，否则用地址
pub fn label(p: &Profile) -> &str {
    if p.name.trim().is_empty() {
        &p.address
    } else {
        p.name.trim()
    }
}

fn path() -> Result<PathBuf> {
    Ok(profiles::config_dir()?.join("topology.json"))
}

pub fn load() -> Topology {
    path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

pub fn save(topology: &Topology) -> Result<()> {
    let p = path()?;
    std::fs::create_dir_all(p.parent().context(tr("路径无效"))?)?;
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(topology)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

fn find<'a>(
    table: &'a [(&'a str, &'a str, &'a str)],
    id: &str,
) -> Option<&'a (&'a str, &'a str, &'a str)> {
    table.iter().find(|(i, _, _)| *i == id)
}

pub fn kind_name(id: &str) -> &'static str {
    find(&KINDS, id).map_or(tr(KINDS[6].1), |k| tr(k.1))
}

impl Topology {
    pub fn node(&self, key: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.key == key)
    }

    /// 取得节点，没有则创建
    pub fn node_mut(&mut self, key: &str) -> &mut Node {
        if let Some(i) = self.nodes.iter().position(|n| n.key == key) {
            return &mut self.nodes[i];
        }
        self.nodes.push(Node {
            key: key.to_string(),
            ..Node::default()
        });
        self.nodes.last_mut().expect("just pushed")
    }

    /// 删掉没有任何信息的节点，以及指向已不存在的服务器的节点和关系
    pub fn prune(&mut self, profiles: &[Profile]) {
        let known = |k: &str| profiles.iter().any(|p| key(p) == k);
        self.nodes.retain(|n| {
            known(&n.key)
                && (n.placed
                    || !(n.role.is_empty()
                        && n.env.is_empty()
                        && n.desc.trim().is_empty()
                        && n.facts.trim().is_empty()))
        });
        self.links.retain(|l| known(&l.from) && known(&l.to));
    }

    /// 应用 AI 通过 `update_topology` 工具提交的更新，返回给 AI 的结果说明
    pub fn apply_update(
        &mut self,
        profiles: &[Profile],
        args: &serde_json::Value,
    ) -> Result<String, String> {
        let text = |v: &serde_json::Value, k: &str| v[k].as_str().map(|t| t.trim().to_string());
        let mut done = Vec::new();
        if let Some(server) = text(args, "server").filter(|s| !s.is_empty()) {
            let key = key(resolve(profiles, &server)?);
            if let Some(role) = text(args, "role") {
                if !ROLES.iter().any(|r| r.0 == role && !role.is_empty()) {
                    return Err(format!("unknown role \"{role}\""));
                }
                self.node_mut(&key).role = role;
                done.push("role");
            }
            if let Some(env) = text(args, "environment") {
                if !ENVS.iter().any(|e| e.0 == env && !env.is_empty()) {
                    return Err(format!("unknown environment \"{env}\""));
                }
                self.node_mut(&key).env = env;
                done.push("environment");
            }
            if let Some(d) = text(args, "description") {
                self.node_mut(&key).desc = d;
                done.push("description");
            }
            if let Some(f) = text(args, "facts") {
                self.node_mut(&key).facts = f;
                done.push("facts");
            }
        }
        let mut added = 0;
        for l in args["links"].as_array().into_iter().flatten() {
            let (Some(from), Some(to)) = (text(l, "from"), text(l, "to")) else {
                return Err("each link needs `from` and `to`".into());
            };
            let (from, to) = (key(resolve(profiles, &from)?), key(resolve(profiles, &to)?));
            if from == to {
                return Err("a link needs two different servers".into());
            }
            let kind = text(l, "kind").unwrap_or_else(|| "other".into());
            if !KINDS.iter().any(|k| k.0 == kind) {
                return Err(format!("unknown link kind \"{kind}\""));
            }
            let note = text(l, "note").unwrap_or_default();
            if !self
                .links
                .iter()
                .any(|x| x.from == from && x.to == to && x.kind == kind)
            {
                self.links.push(Link {
                    from,
                    to,
                    kind,
                    note,
                });
                added += 1;
            }
        }
        if done.is_empty() && added == 0 {
            return Err("nothing to update: give `server` with fields, and/or `links`".into());
        }
        Ok(format!(
            "saved: {}{}",
            done.join(", "),
            if added > 0 {
                format!("; {added} link(s) added")
            } else {
                String::new()
            }
        ))
    }

    /// 给 AI 看的完整描述：全部服务器、各自的角色，以及它们之间的关系
    pub fn render(&self, profiles: &[Profile], current: &str) -> String {
        let mut out = String::new();
        out.push_str(
            "Servers you can manage (pass the name as the `server` argument of the tools):\n",
        );
        for p in profiles {
            let k = key(p);
            out.push_str(&format!("- name: {}\n", label(p)));
            out.push_str(&format!("  login: {}\n", k));
            if k == current {
                out.push_str(
                    "  note: the server this conversation is connected to (default target)\n",
                );
            }
            if let Some(n) = self.node(&k) {
                if let Some((_, _, en)) = find(&ROLES, &n.role).filter(|r| !r.0.is_empty()) {
                    out.push_str(&format!("  role: {en}\n"));
                }
                if let Some((_, _)) = ENVS.iter().find(|(i, _)| *i == n.env && !i.is_empty()) {
                    out.push_str(&format!("  environment: {}\n", n.env));
                }
                if !n.desc.trim().is_empty() {
                    out.push_str(&format!(
                        "  description: {}\n",
                        n.desc.trim().replace('\n', " ")
                    ));
                }
                if !n.facts.trim().is_empty() {
                    out.push_str("  facts:\n");
                    for line in n.facts.trim().lines() {
                        out.push_str(&format!("    {}\n", line.trim_end()));
                    }
                }
            }
            if !p.group.is_empty() && p.group != profiles::DEFAULT_GROUP {
                out.push_str(&format!("  group: {}\n", p.group));
            }
        }
        let name_of = |k: &str| {
            profiles
                .iter()
                .find(|p| key(p) == k)
                .map(|p| label(p).to_string())
        };
        let links: Vec<String> = self
            .links
            .iter()
            .filter_map(|l| {
                let (from, to) = (name_of(&l.from)?, name_of(&l.to)?);
                let verb = find(&KINDS, &l.kind).map_or(KINDS[6].2, |k| k.2);
                let note = l.note.trim();
                Some(if note.is_empty() {
                    format!("- {from} {verb} {to}")
                } else {
                    format!("- {from} {verb} {to} ({note})")
                })
            })
            .collect();
        if !links.is_empty() {
            out.push_str("\nRelationships (direction is from → to):\n");
            out.push_str(&links.join("\n"));
            out.push('\n');
        }
        if !self.notes.trim().is_empty() {
            out.push_str(&format!(
                "\nAdministrator's notes about this environment:\n{}\n",
                self.notes.trim()
            ));
        }
        out
    }
}

/// 把 AI 传来的 `server` 参数解析成已保存的服务器。
/// 依次按“用户名@地址”、名称、地址、主机名精确匹配（不区分大小写），最后按名称唯一的子串匹配。
pub fn resolve<'a>(profiles: &'a [Profile], query: &str) -> Result<&'a Profile, String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Err("server name is empty".into());
    }
    let host = |p: &Profile| {
        let a = p.address.trim();
        match a.rsplit_once(':') {
            Some((h, port)) if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
                h.to_string()
            }
            _ => a.to_string(),
        }
    };
    let exact: [&dyn Fn(&Profile) -> String; 4] = [
        &|p| key(p).to_lowercase(),
        &|p| p.name.trim().to_lowercase(),
        &|p| p.address.trim().to_lowercase(),
        &|p| host(p).to_lowercase(),
    ];
    for field in exact {
        let hits: Vec<&Profile> = profiles.iter().filter(|p| field(p) == q).collect();
        match hits.len() {
            0 => {}
            1 => return Ok(hits[0]),
            _ => return Err(ambiguous(query, &hits)),
        }
    }
    let hits: Vec<&Profile> = profiles
        .iter()
        .filter(|p| label(p).to_lowercase().contains(&q))
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(format!(
            "unknown server \"{query}\". Known servers: {}",
            profiles.iter().map(label).collect::<Vec<_>>().join(", ")
        )),
        _ => Err(ambiguous(query, &hits)),
    }
}

fn ambiguous(query: &str, hits: &[&Profile]) -> String {
    format!(
        "\"{query}\" matches several servers; use the full login: {}",
        hits.iter().map(|p| key(p)).collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, user: &str, address: &str) -> Profile {
        Profile {
            address: address.into(),
            username: user.into(),
            fingerprint: String::new(),
            name: name.into(),
            group: profiles::DEFAULT_GROUP.into(),
            color: 0,
        }
    }

    fn sample() -> Vec<Profile> {
        vec![
            profile("gateway", "admin", "10.0.0.1:7810"),
            profile("db-1", "admin", "10.0.0.2:7810"),
            profile("db-2", "admin", "10.0.0.3:7810"),
        ]
    }

    #[test]
    fn resolves_by_name_address_and_host() {
        let list = sample();
        assert_eq!(resolve(&list, "Gateway").unwrap().address, "10.0.0.1:7810");
        assert_eq!(resolve(&list, "10.0.0.2").unwrap().name, "db-1");
        assert_eq!(resolve(&list, "admin@10.0.0.3:7810").unwrap().name, "db-2");
        assert_eq!(resolve(&list, "gate").unwrap().name, "gateway");
        assert!(resolve(&list, "db").err().unwrap().contains("several"));
        assert!(resolve(&list, "nope")
            .err()
            .unwrap()
            .contains("unknown server"));
    }

    #[test]
    fn renders_roles_and_links() {
        let list = sample();
        let mut t = Topology::default();
        t.node_mut("admin@10.0.0.1:7810").role = "gateway".into();
        t.node_mut("admin@10.0.0.2:7810").role = "db".into();
        t.node_mut("admin@10.0.0.2:7810").env = "prod".into();
        t.links.push(Link {
            from: "admin@10.0.0.1:7810".into(),
            to: "admin@10.0.0.2:7810".into(),
            kind: "depends".into(),
            note: "mysql 3306".into(),
        });
        t.notes = "orders system".into();
        let text = t.render(&list, "admin@10.0.0.1:7810");
        assert!(text.contains("- name: gateway"));
        assert!(text.contains("default target"));
        assert!(text.contains("role: database"));
        assert!(text.contains("environment: prod"));
        assert!(text.contains("- gateway depends on db-1 (mysql 3306)"));
        assert!(text.contains("orders system"));
    }

    #[test]
    fn applies_updates_from_the_assistant() {
        let list = sample();
        let mut t = Topology::default();
        let args = serde_json::json!({
            "server": "db-1", "role": "db", "environment": "prod",
            "description": "MySQL primary", "facts": "- MySQL 8 on 3306",
            "links": [{"from": "gateway", "to": "db-1", "kind": "depends", "note": "3306"}]
        });
        assert!(t.apply_update(&list, &args).unwrap().contains("1 link"));
        t.apply_update(&list, &args).unwrap();
        assert_eq!(t.links.len(), 1);
        let text = t.render(&list, "");
        assert!(text.contains("facts:\n    - MySQL 8 on 3306"));
        let bad = serde_json::json!({"server": "db-1", "role": "king"});
        assert!(t.apply_update(&list, &bad).is_err());
    }

    #[test]
    fn prune_drops_empty_and_orphaned() {
        let list = sample();
        let mut t = Topology::default();
        t.node_mut("admin@10.0.0.1:7810").role = "web".into();
        t.node_mut("admin@10.0.0.2:7810");
        t.node_mut("gone@1.1.1.1").role = "web".into();
        t.links.push(Link {
            from: "gone@1.1.1.1".into(),
            to: "admin@10.0.0.1:7810".into(),
            ..Link::default()
        });
        t.prune(&list);
        assert_eq!(t.nodes.len(), 1);
        assert!(t.links.is_empty());
    }
}
