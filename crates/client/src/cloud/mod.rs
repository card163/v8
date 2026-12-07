//! 多云统一模型与分发层：把各云厂商的云主机、安全组接口抹平成同一组数据结构与操作。
//!
//! 统一约定（沿用阿里云的表示法，前端无需关心厂商差异）：
//! - 方向 `ingress` / `egress`，策略 `accept` / `drop`
//! - 协议大写：TCP / UDP / ICMP / GRE / ALL
//! - 端口范围 `起/止`，如 `22/22`；非 TCP/UDP 协议统一为 `-1/-1`

pub mod aliyun;
pub mod aws;
pub mod guard;
pub mod huawei;
pub mod hub;
pub mod tencent;

pub use hub::{Hub, Level, Load};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Aliyun,
    AliyunIntl,
    Tencent,
    TencentIntl,
    Aws,
    Huawei,
    HuaweiIntl,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Aliyun,
    Tencent,
    Aws,
    Huawei,
}

impl Provider {
    pub const ALL: [Provider; 7] = [
        Provider::Aliyun,
        Provider::AliyunIntl,
        Provider::Tencent,
        Provider::TencentIntl,
        Provider::Aws,
        Provider::Huawei,
        Provider::HuaweiIntl,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Provider::Aliyun => "aliyun",
            Provider::AliyunIntl => "aliyun_intl",
            Provider::Tencent => "tencent",
            Provider::TencentIntl => "tencent_intl",
            Provider::Aws => "aws",
            Provider::Huawei => "huawei",
            Provider::HuaweiIntl => "huawei_intl",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Provider::Aliyun => "阿里云（国内站）",
            Provider::AliyunIntl => "阿里云（国际站）",
            Provider::Tencent => "腾讯云（国内站）",
            Provider::TencentIntl => "腾讯云（国际站）",
            Provider::Aws => "AWS",
            Provider::Huawei => "华为云（国内站）",
            Provider::HuaweiIntl => "华为云（国际站）",
        }
    }

    pub fn family(self) -> Family {
        match self {
            Provider::Aliyun | Provider::AliyunIntl => Family::Aliyun,
            Provider::Tencent | Provider::TencentIntl => Family::Tencent,
            Provider::Aws => Family::Aws,
            Provider::Huawei | Provider::HuaweiIntl => Family::Huawei,
        }
    }

    pub fn intl(self) -> bool {
        matches!(
            self,
            Provider::AliyunIntl | Provider::TencentIntl | Provider::HuaweiIntl
        )
    }

    pub fn default_region(self) -> &'static str {
        match self {
            Provider::Aliyun => "cn-hangzhou",
            Provider::AliyunIntl => "ap-southeast-1",
            Provider::Tencent => "ap-guangzhou",
            Provider::TencentIntl => "ap-singapore",
            Provider::Aws => "us-east-1",
            Provider::Huawei => "cn-north-4",
            Provider::HuaweiIntl => "ap-southeast-1",
        }
    }

    /// 凭证字段在各云控制台里的叫法
    pub fn key_labels(self) -> (&'static str, &'static str) {
        match self.family() {
            Family::Aliyun => ("AccessKey ID", "AccessKey Secret"),
            Family::Tencent => ("SecretId", "SecretKey"),
            Family::Aws => ("Access Key ID", "Secret Access Key"),
            Family::Huawei => ("Access Key（AK）", "Secret Key（SK）"),
        }
    }

    pub fn caps(self) -> Caps {
        let f = self.family();
        Caps {
            drop: matches!(f, Family::Aliyun | Family::Tencent),
            priority: f == Family::Aliyun,
            nic_type: f == Family::Aliyun,
            vpc: matches!(f, Family::Aliyun | Family::Aws),
        }
    }
}

/// 各云支持的规则能力，前端据此显示/隐藏表单项
#[derive(Clone, Copy)]
pub struct Caps {
    pub drop: bool,
    pub priority: bool,
    pub nic_type: bool,
    pub vpc: bool,
}

// ---------- 签名用的小工具 ----------
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn sha256_hex(d: &[u8]) -> String {
    hex(&Sha256::digest(d))
}

pub fn hmac256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 可接受任意长度密钥");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

// ---------- 统一数据结构 ----------
#[derive(Clone, Serialize)]
pub struct Region {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: String,
    pub name: String,
    pub description: String,
    pub vpc_id: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// 云主机（实例）
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    pub id: String,
    pub name: String,
    /// 统一为小写：running / stopped / 其他过渡状态
    pub status: String,
    pub public_ips: Vec<String>,
    pub private_ips: Vec<String>,
    pub vpc_id: String,
    pub group_ids: Vec<String>,
    /// 不支持在本软件里修改安全组时的原因；空串表示可以修改
    pub locked: String,
}

/// 多网卡实例的安全组是按网卡设置的，整体替换容易改错，交给控制台处理
pub const MULTI_NIC: &str = "该实例有多块网卡，安全组需按网卡分别设置，请到云控制台修改";

/// 各云的实例状态词统一：ACTIVE / SHUTOFF（华为云）等映射到 running / stopped
pub fn instance_status(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "active" => "running".into(),
        "shutoff" => "stopped".into(),
        other => other.into(),
    }
}

/// 去掉空项和重复项（保持顺序：腾讯云按顺序决定安全组优先级），至少保留一个
pub fn clean_group_ids(ids: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = vec![];
    for id in ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    if out.is_empty() {
        return Err("云主机至少需要绑定一个安全组".into());
    }
    Ok(out)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Perm {
    pub rule_id: String,
    pub direction: String,
    pub ip_protocol: String,
    pub port_range: String,
    pub policy: String,
    pub priority: String,
    pub nic_type: String,
    pub description: String,
    pub cidr: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub id: String,
    pub name: String,
    pub description: String,
    pub vpc_id: String,
    pub permissions: Vec<Perm>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub direction: String,
    pub ip_protocol: String,
    pub port_range: String,
    pub cidr: String,
    pub policy: Option<String>,
    pub priority: Option<String>,
    pub nic_type: Option<String>,
    pub description: Option<String>,
    pub rule_id: Option<String>,
}

impl Perm {
    pub fn to_rule(&self) -> Rule {
        Rule {
            direction: self.direction.clone(),
            ip_protocol: self.ip_protocol.clone(),
            port_range: self.port_range.clone(),
            cidr: self.cidr.clone(),
            policy: Some(self.policy.clone()),
            priority: Some(self.priority.clone()),
            nic_type: Some(self.nic_type.clone()),
            description: Some(self.description.clone()),
            rule_id: Some(self.rule_id.clone()).filter(|s| !s.is_empty()),
        }
    }

    /// 与一条待删除规则是否是同一条（按内容比较，用于没有稳定规则 ID 的云）
    pub fn matches(&self, n: &Norm) -> bool {
        self.direction == if n.egress { "egress" } else { "ingress" }
            && self.ip_protocol.eq_ignore_ascii_case(&n.proto)
            && self.port_range == n.port()
            && self.cidr.eq_ignore_ascii_case(&n.cidr)
            && self.policy == if n.accept { "accept" } else { "drop" }
            && self.description == n.desc
    }
}

/// 校验并规范化后的规则，各云适配层都从它出发拼请求
#[derive(Clone, Debug)]
pub struct Norm {
    pub egress: bool,
    pub proto: String,
    pub from: i32,
    pub to: i32,
    pub cidr: String,
    pub v6: bool,
    pub accept: bool,
    pub priority: u32,
    pub nic: &'static str,
    pub desc: String,
}

impl Norm {
    pub fn port(&self) -> String {
        if self.proto == "TCP" || self.proto == "UDP" {
            format!("{}/{}", self.from, self.to)
        } else {
            "-1/-1".into()
        }
    }
    pub fn has_ports(&self) -> bool {
        self.proto == "TCP" || self.proto == "UDP"
    }
}

pub fn normalize(r: &Rule) -> Result<Norm, String> {
    let proto = r.ip_protocol.trim().to_uppercase();
    if !["TCP", "UDP", "ICMP", "GRE", "ALL"].contains(&proto.as_str()) {
        return Err("协议不合法".into());
    }
    let (mut from, mut to) = (-1, -1);
    if proto == "TCP" || proto == "UDP" {
        let parsed = r
            .port_range
            .trim()
            .split_once('/')
            .and_then(|(a, b)| Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?)))
            .filter(|(a, b)| *a >= 1 && *b <= 65535 && a <= b);
        match parsed {
            Some((a, b)) => (from, to) = (a, b),
            None => return Err("端口范围格式应为 80/80 或 1/65535".into()),
        }
    } else if r.port_range.trim() != "-1/-1" {
        return Err("该协议端口范围必须为 -1/-1".into());
    }
    let cidr = r.cidr.trim().to_string();
    let v6 = cidr.contains(':');
    let ok = if v6 {
        cidr.bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'/')
    } else {
        let (ip, mask) = cidr.split_once('/').unwrap_or((&cidr, "32"));
        ip.split('.').count() == 4
            && ip.split('.').all(|o| o.parse::<u8>().is_ok())
            && mask.parse::<u8>().is_ok_and(|m| m <= 32)
    };
    if !ok {
        return Err("授权对象 CIDR 不合法".into());
    }
    Ok(Norm {
        egress: r.direction == "egress",
        proto,
        from,
        to,
        cidr,
        v6,
        accept: r.policy.as_deref() != Some("drop"),
        priority: r
            .priority
            .as_deref()
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(1)
            .clamp(1, 100),
        nic: if r.nic_type.as_deref() == Some("intranet") {
            "intranet"
        } else {
            "internet"
        },
        desc: r
            .description
            .clone()
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect(),
    })
}

// ---------- 统一操作 ----------
#[derive(Clone)]
pub struct Cloud {
    pub http: reqwest::Client,
    pub provider: Provider,
    pub id: String,
    pub secret: String,
}

impl Cloud {
    pub fn new(http: &reqwest::Client, provider: Provider, id: &str, secret: &str) -> Self {
        Cloud {
            http: http.clone(),
            provider,
            id: id.into(),
            secret: secret.into(),
        }
    }

    /// 用「列出区域」验证 AccessKey 是否可用
    pub async fn verify(&self) -> Result<(), String> {
        self.regions().await.map(|_| ())
    }

    pub async fn regions(&self) -> Result<Vec<Region>, String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::regions(self).await,
            Family::Tencent => tencent::regions(self).await,
            Family::Aws => aws::regions(self).await,
            Family::Huawei => huawei::regions(self).await,
        }
    }

    pub async fn groups(&self, region: &str) -> Result<Vec<Group>, String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::groups(self, region).await,
            Family::Tencent => tencent::groups(self, region).await,
            Family::Aws => aws::groups(self, region).await,
            Family::Huawei => huawei::groups(self, region).await,
        }
    }

    pub async fn detail(&self, region: &str, id: &str) -> Result<Detail, String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::detail(self, region, id).await,
            Family::Tencent => tencent::detail(self, region, id).await,
            Family::Aws => aws::detail(self, region, id).await,
            Family::Huawei => huawei::detail(self, region, id).await,
        }
    }

    pub async fn create_group(
        &self,
        region: &str,
        name: &str,
        desc: &str,
        vpc: &str,
    ) -> Result<String, String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::create_group(self, region, name, desc, vpc).await,
            Family::Tencent => tencent::create_group(self, region, name, desc).await,
            Family::Aws => aws::create_group(self, region, name, desc, vpc).await,
            Family::Huawei => huawei::create_group(self, region, name, desc).await,
        }
    }

    pub async fn delete_group(&self, region: &str, id: &str) -> Result<(), String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::delete_group(self, region, id).await,
            Family::Tencent => tencent::delete_group(self, region, id).await,
            Family::Aws => aws::delete_group(self, region, id).await,
            Family::Huawei => huawei::delete_group(self, region, id).await,
        }
    }

    pub async fn instances(&self, region: &str) -> Result<Vec<Instance>, String> {
        match self.provider.family() {
            Family::Aliyun => aliyun::instances(self, region).await,
            Family::Tencent => tencent::instances(self, region).await,
            Family::Aws => aws::instances(self, region).await,
            Family::Huawei => huawei::instances(self, region).await,
        }
    }

    /// 把云主机绑定的安全组整体替换为 `ids`
    pub async fn set_instance_groups(
        &self,
        region: &str,
        instance: &str,
        ids: &[String],
    ) -> Result<(), String> {
        let ids = clean_group_ids(ids)?;
        match self.provider.family() {
            Family::Aliyun => aliyun::set_instance_groups(self, region, instance, &ids).await,
            Family::Tencent => tencent::set_instance_groups(self, region, instance, &ids).await,
            Family::Aws => aws::set_instance_groups(self, region, instance, &ids).await,
            Family::Huawei => huawei::set_instance_groups(self, region, instance, &ids).await,
        }
    }

    pub async fn add_rule(&self, region: &str, id: &str, rule: &Rule) -> Result<(), String> {
        let n = normalize(rule)?;
        if !n.accept && !self.provider.caps().drop {
            return Err(format!(
                "{} 的安全组只支持放行规则，不支持拒绝规则",
                self.provider.label()
            ));
        }
        match self.provider.family() {
            Family::Aliyun => aliyun::add(self, region, id, &n).await,
            Family::Tencent => tencent::add(self, region, id, &n).await,
            Family::Aws => aws::add(self, region, id, &n).await,
            Family::Huawei => huawei::add(self, region, id, &n).await,
        }
    }

    pub async fn revoke_rule(&self, region: &str, id: &str, rule: &Rule) -> Result<(), String> {
        let n = normalize(rule)?;
        let rule_id = rule.rule_id.as_deref().filter(|s| !s.is_empty());
        match self.provider.family() {
            Family::Aliyun => aliyun::revoke(self, region, id, &n).await,
            Family::Tencent => tencent::revoke(self, region, id, &n).await,
            Family::Aws => aws::revoke(self, region, id, &n, rule_id).await,
            Family::Huawei => huawei::revoke(self, region, id, &n, rule_id).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(proto: &str, port: &str, cidr: &str) -> Rule {
        Rule {
            direction: "ingress".into(),
            ip_protocol: proto.into(),
            port_range: port.into(),
            cidr: cidr.into(),
            policy: None,
            priority: None,
            nic_type: None,
            description: None,
            rule_id: None,
        }
    }

    #[test]
    fn normalize_validates() {
        assert!(normalize(&rule("tcp", "22/22", "1.2.3.4/32")).is_ok());
        assert!(normalize(&rule("TCP", "22", "1.2.3.4/32")).is_err());
        assert!(normalize(&rule("TCP", "0/10", "1.2.3.4/32")).is_err());
        assert!(normalize(&rule("ICMP", "22/22", "1.2.3.4/32")).is_err());
        assert!(normalize(&rule("ALL", "-1/-1", "0.0.0.0/0")).is_ok());
        assert!(normalize(&rule("TCP", "22/22", "999.1.1.1/32")).is_err());
        assert!(normalize(&rule("TCP", "22/22", "::/0")).unwrap().v6);
        assert!(normalize(&rule("FTP", "22/22", "1.1.1.1/32")).is_err());
    }

    #[test]
    fn provider_ids_roundtrip_with_serde() {
        for p in Provider::ALL {
            let s = serde_json::to_string(&p).unwrap();
            assert_eq!(s, format!("\"{}\"", p.id()));
            assert_eq!(serde_json::from_str::<Provider>(&s).unwrap(), p);
        }
    }

    #[test]
    fn group_ids_are_cleaned_and_never_empty() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            clean_group_ids(&v(&["sg-2", " sg-1 ", "sg-2", ""])).unwrap(),
            v(&["sg-2", "sg-1"])
        );
        assert!(clean_group_ids(&v(&["", " "])).is_err());
        assert!(clean_group_ids(&[]).is_err());
    }

    #[test]
    fn perm_matches_by_content() {
        let mut r = rule("TCP", "22/22", "1.2.3.4/32");
        r.description = Some("x".into());
        let n = normalize(&r).unwrap();
        let p = Perm {
            rule_id: "1".into(),
            direction: "ingress".into(),
            ip_protocol: "TCP".into(),
            port_range: "22/22".into(),
            policy: "accept".into(),
            priority: "1".into(),
            nic_type: "".into(),
            description: "x".into(),
            cidr: "1.2.3.4/32".into(),
        };
        assert!(p.matches(&n));
        let mut q = p.clone();
        q.description = "y".into();
        assert!(!q.matches(&n));
    }
}
