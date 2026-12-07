//! 阿里云 ECS RPC 风格 API 客户端（签名版本 1.0, HMAC-SHA1）。

use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha1::Sha1;
use std::collections::{BTreeMap, HashSet};

use super::{instance_status, Cloud, Detail, Group, Instance, Norm, Perm, Region};

#[derive(Clone)]
pub struct Credentials {
    pub access_key_id: String,
    pub access_key_secret: String,
}

/// RFC3986 百分号编码（阿里云签名要求：仅保留 A-Za-z0-9-_.~）
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn sign(secret: &str, params: &BTreeMap<String, String>) -> String {
    let canonical = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let to_sign = format!("GET&%2F&{}", percent_encode(&canonical));
    let mut mac = Hmac::<Sha1>::new_from_slice(format!("{}&", secret).as_bytes()).unwrap();
    mac.update(to_sign.as_bytes());
    STANDARD.encode(mac.finalize().into_bytes())
}

pub fn valid_region(r: &str) -> bool {
    !r.is_empty()
        && r.len() < 40
        && r.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 调用 ECS API，返回响应 JSON；失败时返回「Code: Message」。
pub async fn call(
    http: &reqwest::Client,
    cred: &Credentials,
    region: &str,
    action: &str,
    extra: &[(&str, String)],
) -> Result<Value, String> {
    if !valid_region(region) {
        return Err("regionId 不合法".into());
    }
    let mut p: BTreeMap<String, String> = BTreeMap::new();
    p.insert("Action".into(), action.into());
    p.insert("Version".into(), "2014-05-26".into());
    p.insert("Format".into(), "JSON".into());
    p.insert("AccessKeyId".into(), cred.access_key_id.clone());
    p.insert("SignatureMethod".into(), "HMAC-SHA1".into());
    p.insert("SignatureVersion".into(), "1.0".into());
    p.insert("SignatureNonce".into(), uuid::Uuid::new_v4().to_string());
    p.insert(
        "Timestamp".into(),
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    );
    p.insert("RegionId".into(), region.into());
    for (k, v) in extra {
        if !v.is_empty() {
            p.insert((*k).into(), v.clone());
        }
    }
    let signature = sign(&cred.access_key_secret, &p);
    let query = p
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .chain(std::iter::once(format!(
            "Signature={}",
            percent_encode(&signature)
        )))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("https://ecs.{}.aliyuncs.com/?{}", region, query);

    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| format!("网络请求失败: {e}"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("响应解析失败: {e}"))?;
    if !status.is_success() || body.get("Code").is_some() {
        let code = body.get("Code").and_then(Value::as_str).unwrap_or("Error");
        let msg = body
            .get("Message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(format!("{code}: {msg}"));
    }
    Ok(body)
}

// ---------- 统一接口适配 ----------
fn cred(c: &Cloud) -> Credentials {
    Credentials {
        access_key_id: c.id.clone(),
        access_key_secret: c.secret.clone(),
    }
}

/// 国际站账号用新加坡接入点，国内站用杭州
fn base_region(c: &Cloud) -> &'static str {
    if c.provider.intl() {
        "ap-southeast-1"
    } else {
        "cn-hangzhou"
    }
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

pub async fn regions(c: &Cloud) -> Result<Vec<Region>, String> {
    let r = call(
        &c.http,
        &cred(c),
        base_region(c),
        "DescribeRegions",
        &[("AcceptLanguage", "zh-CN".into())],
    )
    .await?;
    Ok(r["Regions"]["Region"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|x| Region {
            id: s(&x["RegionId"]),
            name: s(&x["LocalName"]),
        })
        .collect())
}

pub async fn groups(c: &Cloud, region: &str) -> Result<Vec<Group>, String> {
    let mut out: Vec<Group> = vec![];
    for page in 1..=20 {
        let r = call(
            &c.http,
            &cred(c),
            region,
            "DescribeSecurityGroups",
            &[("PageNumber", page.to_string()), ("PageSize", "50".into())],
        )
        .await?;
        let items = r["SecurityGroups"]["SecurityGroup"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let n = items.len();
        out.extend(items.iter().map(|g| Group {
            id: s(&g["SecurityGroupId"]),
            name: s(&g["SecurityGroupName"]),
            description: s(&g["Description"]),
            vpc_id: s(&g["VpcId"]),
            kind: s(&g["SecurityGroupType"]),
        }));
        if n == 0 || out.len() as u64 >= r["TotalCount"].as_u64().unwrap_or(0) {
            break;
        }
    }
    Ok(out)
}

pub async fn detail(c: &Cloud, region: &str, id: &str) -> Result<Detail, String> {
    let mut perms: Vec<Perm> = vec![];
    let mut seen = HashSet::new();
    let mut head = Value::Null;
    for nic in ["internet", "intranet"] {
        let r = call(
            &c.http,
            &cred(c),
            region,
            "DescribeSecurityGroupAttribute",
            &[("SecurityGroupId", id.to_string()), ("NicType", nic.into())],
        )
        .await?;
        if head.is_null() {
            head = r.clone();
        }
        for p in r["Permissions"]["Permission"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let key = p["SecurityGroupRuleId"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| p.to_string());
            if !seen.insert(key) {
                continue;
            }
            let pick = |ks: [&str; 4]| {
                ks.iter()
                    .filter_map(|k| p[*k].as_str())
                    .find(|x| !x.is_empty())
                    .unwrap_or("")
                    .to_string()
            };
            perms.push(Perm {
                rule_id: s(&p["SecurityGroupRuleId"]),
                direction: s(&p["Direction"]).to_lowercase(),
                ip_protocol: s(&p["IpProtocol"]).to_uppercase(),
                port_range: s(&p["PortRange"]),
                policy: s(&p["Policy"]).to_lowercase(),
                priority: s(&p["Priority"]),
                nic_type: s(&p["NicType"]).to_lowercase(),
                description: s(&p["Description"]),
                cidr: pick([
                    "SourceCidrIp",
                    "Ipv6SourceCidrIp",
                    "DestCidrIp",
                    "Ipv6DestCidrIp",
                ]),
            });
        }
    }
    Ok(Detail {
        id: s(&head["SecurityGroupId"]),
        name: s(&head["SecurityGroupName"]),
        description: s(&head["Description"]),
        vpc_id: s(&head["VpcId"]),
        permissions: perms,
    })
}

pub async fn create_group(
    c: &Cloud,
    region: &str,
    name: &str,
    desc: &str,
    vpc: &str,
) -> Result<String, String> {
    let r = call(
        &c.http,
        &cred(c),
        region,
        "CreateSecurityGroup",
        &[
            ("SecurityGroupName", name.chars().take(128).collect()),
            ("Description", desc.chars().take(256).collect()),
            ("VpcId", vpc.trim().to_string()),
        ],
    )
    .await?;
    Ok(s(&r["SecurityGroupId"]))
}

pub async fn delete_group(c: &Cloud, region: &str, id: &str) -> Result<(), String> {
    call(
        &c.http,
        &cred(c),
        region,
        "DeleteSecurityGroup",
        &[("SecurityGroupId", id.to_string())],
    )
    .await
    .map(|_| ())
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().map(s).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default()
}

fn instance_of(i: &Value) -> Instance {
    let vpc = &i["VpcAttributes"];
    let mut public_ips = strings(&i["PublicIpAddress"]["IpAddress"]);
    public_ips.extend(Some(s(&i["EipAddress"]["IpAddress"])).filter(|x| !x.is_empty()));
    let mut private_ips = strings(&vpc["PrivateIpAddress"]["IpAddress"]);
    if private_ips.is_empty() {
        private_ips = strings(&i["InnerIpAddress"]["IpAddress"]); // 经典网络
    }
    Instance {
        id: s(&i["InstanceId"]),
        name: s(&i["InstanceName"]),
        status: instance_status(&s(&i["Status"])),
        public_ips,
        private_ips,
        vpc_id: s(&vpc["VpcId"]),
        group_ids: strings(&i["SecurityGroupIds"]["SecurityGroupId"]),
        locked: String::new(),
    }
}

pub async fn instances(c: &Cloud, region: &str) -> Result<Vec<Instance>, String> {
    let mut out: Vec<Instance> = vec![];
    for page in 1..=20 {
        let r = call(
            &c.http,
            &cred(c),
            region,
            "DescribeInstances",
            &[("PageNumber", page.to_string()), ("PageSize", "100".into())],
        )
        .await?;
        let items = r["Instances"]["Instance"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let n = items.len();
        out.extend(items.iter().map(instance_of));
        if n == 0 || out.len() as u64 >= r["TotalCount"].as_u64().unwrap_or(0) {
            break;
        }
    }
    Ok(out)
}

pub async fn set_instance_groups(
    c: &Cloud,
    region: &str,
    instance: &str,
    ids: &[String],
) -> Result<(), String> {
    let keys: Vec<String> = (1..=ids.len())
        .map(|i| format!("SecurityGroupIds.{i}"))
        .collect();
    let mut p = vec![("InstanceId", instance.to_string())];
    p.extend(keys.iter().map(String::as_str).zip(ids.iter().cloned()));
    call(&c.http, &cred(c), region, "ModifyInstanceAttribute", &p)
        .await
        .map(|_| ())
}

fn rule_params(n: &Norm, id: &str, with_desc: bool) -> Vec<(&'static str, String)> {
    let key = match (n.egress, n.v6) {
        (false, false) => "SourceCidrIp",
        (false, true) => "Ipv6SourceCidrIp",
        (true, false) => "DestCidrIp",
        (true, true) => "Ipv6DestCidrIp",
    };
    let mut p = vec![
        ("SecurityGroupId", id.to_string()),
        ("IpProtocol", n.proto.clone()),
        ("PortRange", n.port()),
        (key, n.cidr.clone()),
        ("Policy", if n.accept { "accept" } else { "drop" }.into()),
        ("Priority", n.priority.to_string()),
        ("NicType", n.nic.into()),
    ];
    if with_desc {
        p.push(("Description", n.desc.clone()));
    }
    p
}

pub async fn add(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let action = if n.egress {
        "AuthorizeSecurityGroupEgress"
    } else {
        "AuthorizeSecurityGroup"
    };
    call(&c.http, &cred(c), region, action, &rule_params(n, id, true))
        .await
        .map(|_| ())
}

pub async fn revoke(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let action = if n.egress {
        "RevokeSecurityGroupEgress"
    } else {
        "RevokeSecurityGroup"
    };
    call(
        &c.http,
        &cred(c),
        region,
        action,
        &rule_params(n, id, false),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_rfc3986() {
        assert_eq!(percent_encode("a b*~/中"), "a%20b%2A~%2F%E4%B8%AD");
    }

    #[test]
    fn signature_is_deterministic_and_sorted() {
        let mut a = BTreeMap::new();
        a.insert("B".to_string(), "2".to_string());
        a.insert("A".to_string(), "1".to_string());
        let mut b = BTreeMap::new();
        b.insert("A".to_string(), "1".to_string());
        b.insert("B".to_string(), "2".to_string());
        assert_eq!(sign("s", &a), sign("s", &b));
        assert_ne!(sign("s", &a), sign("t", &a));
    }

    #[test]
    fn instances_map() {
        let i = instance_of(&serde_json::json!({
            "InstanceId": "i-1", "InstanceName": "web", "Status": "Running",
            "PublicIpAddress": { "IpAddress": [] }, "EipAddress": { "IpAddress": "8.8.8.8" },
            "VpcAttributes": { "VpcId": "vpc-1", "PrivateIpAddress": { "IpAddress": ["10.0.0.2"] } },
            "SecurityGroupIds": { "SecurityGroupId": ["sg-1", "sg-2"] },
        }));
        assert_eq!((i.status.as_str(), i.vpc_id.as_str()), ("running", "vpc-1"));
        assert_eq!(
            (i.public_ips, i.private_ips),
            (vec!["8.8.8.8".to_string()], vec!["10.0.0.2".to_string()])
        );
        assert_eq!(i.group_ids, ["sg-1", "sg-2"]);
    }

    #[test]
    fn region_validation() {
        assert!(valid_region("cn-hangzhou"));
        assert!(!valid_region("evil.com/x"));
    }
}
