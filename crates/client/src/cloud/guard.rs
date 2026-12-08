//! 公网 IP 守护：检测本机公网 IP 是否已在安全组放行 22 端口，并支持一键替换。
//!
//! 安全约束：只会修改「描述等于标记」的入方向 TCP 22/22 放行规则，其他规则一律不动。
//! 标记沿用旧版独立程序 aliwf 的取值，已有规则可继续被管理。

use super::{Cloud, Perm, Rule};
use anyhow::{anyhow, Context, Result};
use ops_client::i18n::tr;
use ops_client::tf;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::time::Duration;

/// IP 守护创建的 22 端口放行规则的标记（规则描述）
pub const TAG: &str = "aliwf-ssh-guard";
/// 「放行代理出口 IP」创建的规则标记，与 IP 守护的规则互不替换
pub const PROXY_TAG: &str = "aliwf-proxy-ssh";
const SSH_PORT: u32 = 22;
/// 国内服务排在前面：开了 TUN/全局代理时，国外站点常被分流到代理，而云厂商国内接口走直连
const IP_SERVICES: [&str; 4] = [
    "https://myip.ipip.net",
    "https://api.ipify.org",
    "https://ipv4.icanhazip.com",
    "https://checkip.amazonaws.com",
];

/// 要守护的安全组
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Watch {
    pub uid: String,
    pub region: String,
    pub sg_id: String,
    pub name: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ok,
    Missing,
    Failed,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub watch: Watch,
    pub state: State,
    /// 由本软件创建的 22 端口规则当前放行的 CIDR
    pub managed: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub ip: Option<String>,
    pub ip_error: Option<String>,
    /// 最近一次检测的时间（Unix 秒）
    pub checked_at: Option<i64>,
    pub items: Vec<Item>,
}

/// 构建访问云接口或检测公网 IP 的 HTTP 客户端。
///
/// 云接口跟随客户端里设置的本机代理；公网 IP 检测始终直连，
/// 这样测到的是本机真实出口，而不是代理的出口。
pub fn build_client(via_proxy: bool) -> Result<reqwest::Client> {
    build_client_timeout(via_proxy, Duration::from_secs(30))
}

/// 同 [`build_client`]，可指定整个请求的超时（下载大文件时需要更长）
pub fn build_client_timeout(via_proxy: bool, timeout: Duration) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        // 不复用空闲连接：休眠唤醒、切换网络或代理后，旧连接可能仍走旧线路
        .pool_max_idle_per_host(0)
        .no_proxy();
    if via_proxy {
        if let Some(p) = ops_client::proxy::current() {
            b = b.proxy(proxy_of(&p)?);
        }
    }
    b.build().context(tr("创建网络客户端失败"))
}

fn proxy_of(p: &ops_proto::ProxySettings) -> Result<reqwest::Proxy> {
    let scheme = match p.kind {
        ops_proto::ProxyKind::Http => "http",
        ops_proto::ProxyKind::Socks5 => "socks5h",
    };
    let host = p.host.trim();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let proxy = reqwest::Proxy::all(format!("{scheme}://{host}:{}", p.port))
        .map_err(|_| anyhow!(tr("代理地址不合法")))?;
    Ok(if p.username.is_empty() {
        proxy
    } else {
        proxy.basic_auth(&p.username, &p.password)
    })
}

/// 取文本里第一个 IPv4（兼容纯 IP 和「当前 IP：1.2.3.4 来自于：…」两种返回）
fn first_ipv4(text: &str) -> Option<Ipv4Addr> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|t| t.parse().ok())
}

pub async fn detect_ip(http: &reqwest::Client) -> Result<Ipv4Addr> {
    for url in IP_SERVICES {
        let Ok(resp) = http.get(url).timeout(Duration::from_secs(8)).send().await else {
            continue;
        };
        let Ok(text) = resp.text().await else {
            continue;
        };
        if let Some(ip) = first_ipv4(&text) {
            return Ok(ip);
        }
    }
    Err(anyhow!(tr("无法获取公网 IP，请检查网络")))
}

fn cidr_contains(cidr: &str, ip: Ipv4Addr) -> bool {
    let (net, bits) = cidr.split_once('/').unwrap_or((cidr, "32"));
    let (Ok(net), Ok(bits)) = (net.parse::<Ipv4Addr>(), bits.parse::<u32>()) else {
        return false;
    };
    if bits > 32 {
        return false;
    }
    let mask = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits)
    };
    u32::from(net) & mask == u32::from(ip) & mask
}

fn covers_port(p: &Perm, port: u32) -> bool {
    let proto = p.ip_protocol.to_uppercase();
    if proto == "ALL" {
        return true;
    }
    if proto != "TCP" {
        return false;
    }
    p.port_range
        .split_once('/')
        .and_then(|(a, b)| Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?)))
        .is_some_and(|(a, b)| a <= i64::from(port) && i64::from(port) <= b)
}

fn is_ingress_accept(p: &Perm) -> bool {
    p.direction == "ingress" && p.policy == "accept"
}

/// 该 IP 是否已被任一入方向放行规则覆盖 22 端口
fn ip_allowed(perms: &[Perm], ip: Ipv4Addr) -> bool {
    perms
        .iter()
        .any(|p| is_ingress_accept(p) && covers_port(p, SSH_PORT) && cidr_contains(&p.cidr, ip))
}

/// 由本软件创建的 22 端口规则：入方向、放行、TCP 22/22、描述等于指定标记
fn managed_rules<'a>(perms: &'a [Perm], tag: &str) -> Vec<&'a Perm> {
    perms
        .iter()
        .filter(|p| {
            is_ingress_accept(p)
                && p.description == tag
                && p.ip_protocol.eq_ignore_ascii_case("TCP")
                && p.port_range == "22/22"
                && !p.cidr.is_empty()
        })
        .collect()
}

async fn check_item(cloud: &Cloud, w: &Watch, ip: Ipv4Addr) -> Item {
    let mut item = Item {
        watch: w.clone(),
        state: State::Ok,
        managed: vec![],
        error: None,
    };
    match cloud.detail(&w.region, &w.sg_id).await {
        Ok(d) => {
            item.managed = managed_rules(&d.permissions, TAG)
                .iter()
                .map(|p| p.cidr.clone())
                .collect();
            if !ip_allowed(&d.permissions, ip) {
                item.state = State::Missing;
            }
        }
        Err(e) => {
            item.state = State::Failed;
            item.error = Some(e);
        }
    }
    item
}

/// 检测一次：先取本机公网 IP，再逐个检查守护的安全组
pub async fn check(cloud: &Cloud, watches: &[Watch], ip_client: &reqwest::Client) -> Status {
    let mut status = Status {
        checked_at: Some(chrono::Utc::now().timestamp()),
        ..Default::default()
    };
    if watches.is_empty() {
        return status;
    }
    match detect_ip(ip_client).await {
        Err(e) => status.ip_error = Some(format!("{e:#}")),
        Ok(ip) => {
            status.ip = Some(ip.to_string());
            for w in watches {
                status.items.push(check_item(cloud, w, ip).await);
            }
        }
    }
    status
}

/// 在安全组里放行 `cidr` 的 22 端口，并撤销同一标记下的旧规则。只动描述等于 `tag` 的规则。
/// 先添加后删除：中途失败也不会把自己锁在外面。
pub async fn replace_tagged(
    cloud: &Cloud,
    region: &str,
    sg_id: &str,
    tag: &str,
    cidr: &str,
) -> Result<()> {
    let detail = cloud.detail(region, sg_id).await.map_err(|e| anyhow!(e))?;
    let old = managed_rules(&detail.permissions, tag);
    // 网卡类型仅阿里云需要：专有网络安全组用内网，经典网络用公网
    let nic = if detail.vpc_id.is_empty() {
        "internet"
    } else {
        "intranet"
    };
    if !old.iter().any(|p| p.cidr == cidr) {
        let rule = Rule {
            direction: "ingress".into(),
            ip_protocol: "TCP".into(),
            port_range: "22/22".into(),
            cidr: cidr.to_string(),
            policy: Some("accept".into()),
            priority: Some("1".into()),
            nic_type: Some(nic.into()),
            description: Some(tag.into()),
            rule_id: None,
        };
        cloud
            .add_rule(region, sg_id, &rule)
            .await
            .map_err(|e| anyhow!(e))?;
    }
    for p in old.iter().filter(|p| p.cidr != cidr) {
        let mut rule = p.to_rule();
        if p.nic_type.is_empty() {
            rule.nic_type = Some(nic.into());
        }
        cloud
            .revoke_rule(region, sg_id, &rule)
            .await
            .map_err(|e| anyhow!(e))?;
    }
    Ok(())
}

/// 一键替换：放行当前公网 IP 的 22 端口，撤销本软件创建的旧规则。返回新放行的 CIDR。
pub async fn fix_ip(cloud: &Cloud, w: &Watch, ip_client: &reqwest::Client) -> Result<String> {
    let ip = detect_ip(ip_client).await?;
    let cidr = format!("{ip}/32");
    replace_tagged(cloud, &w.region, &w.sg_id, TAG, &cidr).await?;
    Ok(cidr)
}

/// 放行代理出口 IP 的 22 端口：对所有已开启守护的安全组生效，返回每个安全组的结果
pub async fn allow_proxy_ip(
    cloud: &Cloud,
    watches: &[Watch],
    proxy_client: &reqwest::Client,
) -> Result<(String, Vec<(String, Result<()>)>)> {
    if watches.is_empty() {
        return Err(anyhow!(tr(
            "还没有开启 IP 守护的安全组。请先在安全组详情里开启「守护本机公网 IP 的 22 端口」"
        )));
    }
    let ip = detect_ip(proxy_client)
        .await
        .map_err(|_| anyhow!(tr("通过代理无法访问网络，请检查代理设置")))?;
    let cidr = format!("{ip}/32");
    let mut out = vec![];
    for w in watches {
        let r = replace_tagged(cloud, &w.region, &w.sg_id, PROXY_TAG, &cidr).await;
        out.push((w.name.clone(), r));
    }
    Ok((ip.to_string(), out))
}

/// 提醒文案：哪些安全组没有放行当前 IP
pub fn missing_message(status: &Status) -> Option<String> {
    let names: Vec<&str> = status
        .items
        .iter()
        .filter(|i| i.state == State::Missing)
        .map(|i| i.watch.name.as_str())
        .collect();
    if names.is_empty() {
        return None;
    }
    Some(tf!(
        "公网 IP {} 未放行 22 端口：{}",
        status.ip.clone().unwrap_or_default(),
        names.join("、")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn perm(dir: &str, policy: &str, proto: &str, port: &str, cidr: &str, desc: &str) -> Perm {
        Perm {
            rule_id: String::new(),
            direction: dir.into(),
            ip_protocol: proto.into(),
            port_range: port.into(),
            policy: policy.into(),
            priority: "1".into(),
            nic_type: String::new(),
            description: desc.into(),
            cidr: cidr.into(),
        }
    }

    #[test]
    fn cidr_matching() {
        assert!(cidr_contains("1.2.3.4/32", ip("1.2.3.4")));
        assert!(!cidr_contains("1.2.3.4/32", ip("1.2.3.5")));
        assert!(cidr_contains("10.0.0.0/8", ip("10.9.9.9")));
        assert!(cidr_contains("0.0.0.0/0", ip("8.8.8.8")));
        assert!(!cidr_contains("", ip("8.8.8.8")));
        assert!(!cidr_contains("1.2.3.4/33", ip("1.2.3.4")));
    }

    #[test]
    fn allowed_detection() {
        let perms = vec![
            perm("ingress", "accept", "TCP", "22/22", "1.2.3.4/32", ""),
            perm("ingress", "accept", "TCP", "1/65535", "5.5.5.0/24", ""),
            perm("ingress", "accept", "ALL", "-1/-1", "6.6.6.6/32", ""),
            perm("ingress", "drop", "TCP", "22/22", "7.7.7.7/32", ""),
            perm("egress", "accept", "TCP", "22/22", "8.8.8.8/32", ""),
            perm("ingress", "accept", "TCP", "80/80", "9.9.9.9/32", ""),
            perm(
                "ingress",
                "accept",
                "TEMPLATE",
                "TEMPLATE",
                "模板:ipm-1",
                "",
            ),
        ];
        assert!(ip_allowed(&perms, ip("1.2.3.4")));
        assert!(ip_allowed(&perms, ip("5.5.5.5")));
        assert!(ip_allowed(&perms, ip("6.6.6.6")));
        assert!(!ip_allowed(&perms, ip("7.7.7.7"))); // 拒绝规则不算放行
        assert!(!ip_allowed(&perms, ip("8.8.8.8"))); // 出方向不算
        assert!(!ip_allowed(&perms, ip("9.9.9.9"))); // 端口不是 22
    }

    #[test]
    fn only_tagged_rules_are_managed() {
        let perms = vec![
            perm("ingress", "accept", "TCP", "22/22", "1.1.1.1/32", TAG),
            perm("ingress", "accept", "TCP", "22/22", "2.2.2.2/32", "办公室"),
            perm("ingress", "accept", "TCP", "80/80", "3.3.3.3/32", TAG),
        ];
        let m = managed_rules(&perms, TAG);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].cidr, "1.1.1.1/32");
        // 代理放行规则与 IP 守护规则互不干扰
        let mixed = vec![
            perm("ingress", "accept", "TCP", "22/22", "1.1.1.1/32", TAG),
            perm("ingress", "accept", "TCP", "22/22", "9.9.9.9/32", PROXY_TAG),
        ];
        assert_eq!(managed_rules(&mixed, TAG)[0].cidr, "1.1.1.1/32");
        assert_eq!(managed_rules(&mixed, PROXY_TAG)[0].cidr, "9.9.9.9/32");
    }

    #[test]
    fn parses_plain_and_ipip_format() {
        assert_eq!(first_ipv4("1.2.3.4\n"), "1.2.3.4".parse().ok());
        assert_eq!(
            first_ipv4("当前 IP：175.160.134.31  来自于：中国 辽宁 沈阳  联通"),
            "175.160.134.31".parse().ok()
        );
        assert_eq!(first_ipv4("<html>error</html>"), None);
    }
}
