//! 腾讯云（国内站 / 国际站）：云服务器 CVM 与私有网络 VPC 的安全组接口，签名方式 TC3-HMAC-SHA256。
//!
//! 腾讯云安全组规则没有稳定的规则 ID，只有「当前版本下的序号 PolicyIndex」，
//! 删除一条规则后其后规则的序号都会变，所以删除前总是先重新读取最新版本与序号。

use super::{
    hmac256, instance_status, sha256_hex, Cloud, Detail, Group, Instance, Norm, Perm, Region,
};
use serde_json::{json, Value};

const VERSION: &str = "2017-03-12";

fn host(c: &Cloud, service: &str) -> String {
    format!(
        "{service}.{}tencentcloudapi.com",
        if c.provider.intl() { "intl." } else { "" }
    )
}

/// 计算 TC3-HMAC-SHA256 的 Authorization 头
fn authorization(
    id: &str,
    secret: &str,
    host: &str,
    action: &str,
    ts: i64,
    payload: &str,
) -> String {
    let date = chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string();
    let service = host.split('.').next().unwrap_or("");
    let canonical = format!(
        "POST\n/\n\ncontent-type:application/json; charset=utf-8\nhost:{host}\nx-tc-action:{}\n\ncontent-type;host;x-tc-action\n{}",
        action.to_lowercase(),
        sha256_hex(payload.as_bytes())
    );
    let scope = format!("{date}/{service}/tc3_request");
    let to_sign = format!(
        "TC3-HMAC-SHA256\n{ts}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let k_date = hmac256(format!("TC3{secret}").as_bytes(), date.as_bytes());
    let k_service = hmac256(&k_date, service.as_bytes());
    let k_signing = hmac256(&k_service, b"tc3_request");
    let signature = super::hex(&hmac256(&k_signing, to_sign.as_bytes()));
    format!(
        "TC3-HMAC-SHA256 Credential={id}/{scope}, SignedHeaders=content-type;host;x-tc-action, Signature={signature}"
    )
}

async fn call(
    c: &Cloud,
    service: &str,
    region: &str,
    action: &str,
    body: Value,
) -> Result<Value, String> {
    if !region.is_empty() && !super::aliyun::valid_region(region) {
        return Err("regionId 不合法".into());
    }
    let host = host(c, service);
    let payload = body.to_string();
    let ts = chrono::Utc::now().timestamp();
    let mut req = c
        .http
        .post(format!("https://{host}/"))
        .header("Content-Type", "application/json; charset=utf-8")
        .header("X-TC-Action", action)
        .header("X-TC-Version", VERSION)
        .header("X-TC-Timestamp", ts.to_string())
        .header(
            "Authorization",
            authorization(&c.id, &c.secret, &host, action, ts, &payload),
        )
        .body(payload);
    if !region.is_empty() {
        req = req.header("X-TC-Region", region);
    }
    let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("响应解析失败: {e}"))?;
    let r = v.get("Response").cloned().unwrap_or(Value::Null);
    if let Some(err) = r.get("Error") {
        let code = err["Code"].as_str().unwrap_or("Error");
        let msg = err["Message"].as_str().unwrap_or("未知错误");
        return Err(format!("{code}: {msg}"));
    }
    if r.is_null() {
        return Err("响应格式异常".into());
    }
    Ok(r)
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// 内置区域列表：账号没有 cvm:DescribeRegions 权限时使用
const FALLBACK_REGIONS: &[(&str, &str)] = &[
    ("ap-guangzhou", "华南地区（广州）"),
    ("ap-shanghai", "华东地区（上海）"),
    ("ap-nanjing", "华东地区（南京）"),
    ("ap-beijing", "华北地区（北京）"),
    ("ap-chengdu", "西南地区（成都）"),
    ("ap-chongqing", "西南地区（重庆）"),
    ("ap-hongkong", "港澳台地区（中国香港）"),
    ("ap-singapore", "亚太东南（新加坡）"),
    ("ap-bangkok", "亚太东南（曼谷）"),
    ("ap-jakarta", "亚太东南（雅加达）"),
    ("ap-seoul", "亚太东北（首尔）"),
    ("ap-tokyo", "亚太东北（东京）"),
    ("na-siliconvalley", "美国西部（硅谷）"),
    ("na-ashburn", "美国东部（弗吉尼亚）"),
    ("na-toronto", "北美地区（多伦多）"),
    ("eu-frankfurt", "欧洲地区（法兰克福）"),
    ("sa-saopaulo", "南美地区（圣保罗）"),
];

fn is_auth_error(e: &str) -> bool {
    e.contains("Unauthorized")
        || e.contains("OperationDenied")
        || e.contains("UnsupportedOperation")
}

pub async fn regions(c: &Cloud) -> Result<Vec<Region>, String> {
    match call(c, "cvm", "", "DescribeRegions", json!({})).await {
        Ok(r) => Ok(r["RegionSet"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter(|x| x["RegionState"].as_str().is_none_or(|st| st == "AVAILABLE"))
            .map(|x| Region {
                id: s(&x["Region"]),
                name: s(&x["RegionName"]),
            })
            .collect()),
        // 没有列区域的权限：改用 VPC 接口确认密钥有效，区域用内置列表
        Err(e) if is_auth_error(&e) => {
            let base = if c.provider.intl() {
                "ap-singapore"
            } else {
                "ap-guangzhou"
            };
            call(
                c,
                "vpc",
                base,
                "DescribeSecurityGroups",
                json!({ "Limit": "1" }),
            )
            .await?;
            Ok(FALLBACK_REGIONS
                .iter()
                .map(|(id, name)| Region {
                    id: id.to_string(),
                    name: name.to_string(),
                })
                .collect())
        }
        Err(e) => Err(e),
    }
}

fn group_of(g: &Value) -> Group {
    Group {
        id: s(&g["SecurityGroupId"]),
        name: s(&g["SecurityGroupName"]),
        description: s(&g["SecurityGroupDesc"]),
        vpc_id: String::new(),
        kind: String::new(),
    }
}

pub async fn groups(c: &Cloud, region: &str) -> Result<Vec<Group>, String> {
    let mut out: Vec<Group> = vec![];
    for page in 0..20 {
        let r = call(
            c,
            "vpc",
            region,
            "DescribeSecurityGroups",
            json!({ "Limit": "100", "Offset": (page * 100).to_string() }),
        )
        .await?;
        let items = r["SecurityGroupSet"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let n = items.len();
        out.extend(items.iter().map(group_of));
        if n == 0 || out.len() as u64 >= r["TotalCount"].as_u64().unwrap_or(0) {
            break;
        }
    }
    Ok(out)
}

/// 腾讯云端口字段（"22"、"80,443"、"8000-9000"、"ALL"）转统一的「起/止」列表
fn port_ranges(proto: &str, port: &str) -> Vec<String> {
    if proto != "TCP" && proto != "UDP" {
        return vec!["-1/-1".into()];
    }
    let port = port.trim();
    if port.is_empty() || port.eq_ignore_ascii_case("ALL") {
        return vec!["1/65535".into()];
    }
    port.split(',')
        .map(|part| match part.trim().split_once('-') {
            Some((a, b)) => format!("{}/{}", a.trim(), b.trim()),
            None => format!("{0}/{0}", part.trim()),
        })
        .collect()
}

fn perms_of(set: &Value) -> Vec<Perm> {
    let mut out = vec![];
    for (dir, key) in [("ingress", "Ingress"), ("egress", "Egress")] {
        for p in set[key].as_array().cloned().unwrap_or_default() {
            let uses_template = !p["ServiceTemplate"]["ServiceId"]
                .as_str()
                .unwrap_or("")
                .is_empty()
                || !p["ServiceTemplate"]["ServiceGroupId"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty();
            // 用了「参数模板」的规则无法判断具体协议端口，标记为 TEMPLATE，保证不会被当成放行规则
            let proto = if uses_template {
                "TEMPLATE".to_string()
            } else {
                s(&p["Protocol"]).to_uppercase()
            };
            let template_cidr = ["AddressId", "AddressGroupId"]
                .iter()
                .map(|k| s(&p["AddressTemplate"][*k]))
                .find(|x| !x.is_empty())
                .map(|x| format!("模板:{x}"));
            let cidr = [s(&p["CidrBlock"]), s(&p["Ipv6CidrBlock"])]
                .into_iter()
                .find(|x| !x.is_empty())
                .or(template_cidr)
                .unwrap_or_default();
            let ports = if uses_template {
                vec!["TEMPLATE".to_string()]
            } else {
                port_ranges(&proto, &s(&p["Port"]))
            };
            for port in ports {
                out.push(Perm {
                    rule_id: s(&p["PolicyIndex"]),
                    direction: dir.into(),
                    ip_protocol: proto.clone(),
                    port_range: port,
                    policy: s(&p["Action"]).to_lowercase(),
                    priority: s(&p["PolicyIndex"])
                        .parse::<u32>()
                        .map(|i| (i + 1).to_string())
                        .unwrap_or_default(),
                    nic_type: String::new(),
                    description: s(&p["PolicyDescription"]),
                    cidr: cidr.clone(),
                });
            }
        }
    }
    out
}

async fn policies(c: &Cloud, region: &str, id: &str) -> Result<Value, String> {
    let r = call(
        c,
        "vpc",
        region,
        "DescribeSecurityGroupPolicies",
        json!({ "SecurityGroupId": id }),
    )
    .await?;
    Ok(r["SecurityGroupPolicySet"].clone())
}

pub async fn detail(c: &Cloud, region: &str, id: &str) -> Result<Detail, String> {
    let g = call(
        c,
        "vpc",
        region,
        "DescribeSecurityGroups",
        json!({ "SecurityGroupIds": [id] }),
    )
    .await?;
    let head = g["SecurityGroupSet"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or("安全组不存在")?;
    let set = policies(c, region, id).await?;
    let mut d = group_of(head);
    d.id = id.to_string();
    Ok(Detail {
        id: d.id,
        name: d.name,
        description: d.description,
        vpc_id: String::new(),
        permissions: perms_of(&set),
    })
}

pub async fn create_group(
    c: &Cloud,
    region: &str,
    name: &str,
    desc: &str,
) -> Result<String, String> {
    let desc = if desc.trim().is_empty() { name } else { desc };
    let r = call(
        c,
        "vpc",
        region,
        "CreateSecurityGroup",
        json!({ "GroupName": name.chars().take(60).collect::<String>(), "GroupDescription": desc.chars().take(100).collect::<String>() }),
    )
    .await?;
    Ok(s(&r["SecurityGroup"]["SecurityGroupId"]))
}

pub async fn delete_group(c: &Cloud, region: &str, id: &str) -> Result<(), String> {
    call(
        c,
        "vpc",
        region,
        "DeleteSecurityGroup",
        json!({ "SecurityGroupId": id }),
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
    Instance {
        id: s(&i["InstanceId"]),
        name: s(&i["InstanceName"]),
        status: instance_status(&s(&i["InstanceState"])),
        public_ips: strings(&i["PublicIpAddresses"]),
        private_ips: strings(&i["PrivateIpAddresses"]),
        vpc_id: s(&i["VirtualPrivateCloud"]["VpcId"]),
        group_ids: strings(&i["SecurityGroupIds"]),
        locked: String::new(),
    }
}

pub async fn instances(c: &Cloud, region: &str) -> Result<Vec<Instance>, String> {
    let mut out: Vec<Instance> = vec![];
    for page in 0..20 {
        // CVM 接口的分页参数是整数（VPC 接口则是字符串）
        let r = call(
            c,
            "cvm",
            region,
            "DescribeInstances",
            json!({ "Limit": 100, "Offset": page * 100 }),
        )
        .await?;
        let items = r["InstanceSet"].as_array().cloned().unwrap_or_default();
        let n = items.len();
        out.extend(items.iter().map(instance_of));
        if n == 0 || out.len() as u64 >= r["TotalCount"].as_u64().unwrap_or(0) {
            break;
        }
    }
    Ok(out)
}

/// `ids` 的顺序即安全组优先级
pub async fn set_instance_groups(
    c: &Cloud,
    region: &str,
    instance: &str,
    ids: &[String],
) -> Result<(), String> {
    call(
        c,
        "cvm",
        region,
        "ModifyInstancesAttribute",
        json!({ "InstanceIds": [instance], "SecurityGroups": ids }),
    )
    .await
    .map(|_| ())
}

fn port_text(n: &Norm) -> String {
    if !n.has_ports() {
        "ALL".into()
    } else if n.from == n.to {
        n.from.to_string()
    } else {
        format!("{}-{}", n.from, n.to)
    }
}

/// 新规则插入到最前面（PolicyIndex 0），否则会排在末尾的拒绝规则之后而不生效
pub async fn add(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let version = s(&policies(c, region, id).await?["Version"]);
    let mut policy = json!({
        "Protocol": n.proto,
        "Port": port_text(n),
        "Action": if n.accept { "ACCEPT" } else { "DROP" },
        "PolicyDescription": n.desc,
        "PolicyIndex": 0,
    });
    if n.proto == "ICMP" || n.proto == "GRE" {
        policy.as_object_mut().unwrap().remove("Port");
    }
    policy[if n.v6 { "Ipv6CidrBlock" } else { "CidrBlock" }] = json!(n.cidr);
    let dir = if n.egress { "Egress" } else { "Ingress" };
    call(
        c,
        "vpc",
        region,
        "CreateSecurityGroupPolicies",
        json!({ "SecurityGroupId": id, "SecurityGroupPolicySet": { "Version": version, dir: [policy] } }),
    )
    .await
    .map(|_| ())
}

pub async fn revoke(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let set = policies(c, region, id).await?;
    let version = s(&set["Version"]);
    let dir = if n.egress { "Egress" } else { "Ingress" };
    let policy = set[dir]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|p| {
            perms_of(&json!({ dir: [p] }))
                .iter()
                .any(|perm| perm.matches(n))
        })
        .ok_or("未找到匹配的规则，可能已被删除")?;
    call(
        c,
        "vpc",
        region,
        "DeleteSecurityGroupPolicies",
        json!({ "SecurityGroupId": id, "SecurityGroupPolicySet": { "Version": version, dir: [{ "PolicyIndex": policy["PolicyIndex"] }] } }),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_errors_trigger_region_fallback() {
        assert!(is_auth_error("UnauthorizedOperation: not allowed"));
        assert!(is_auth_error("AuthFailure.UnauthorizedOperation: x"));
        assert!(!is_auth_error("AuthFailure.SecretIdNotFound: x"));
        assert!(!is_auth_error("AuthFailure.SignatureFailure: x"));
    }

    #[test]
    fn instances_map() {
        let i = instance_of(&json!({
            "InstanceId": "ins-1", "InstanceName": "web", "InstanceState": "STOPPED",
            "PublicIpAddresses": null, "PrivateIpAddresses": ["10.0.0.2"],
            "VirtualPrivateCloud": { "VpcId": "vpc-1" }, "SecurityGroupIds": ["sg-2", "sg-1"],
        }));
        assert_eq!((i.status.as_str(), i.public_ips.len()), ("stopped", 0));
        assert_eq!(i.group_ids, ["sg-2", "sg-1"]);
    }

    #[test]
    fn port_conversion() {
        assert_eq!(port_ranges("TCP", "22"), ["22/22"]);
        assert_eq!(port_ranges("TCP", "8000-9000"), ["8000/9000"]);
        assert_eq!(port_ranges("TCP", "80,443"), ["80/80", "443/443"]);
        assert_eq!(port_ranges("TCP", "ALL"), ["1/65535"]);
        assert_eq!(port_ranges("ICMP", ""), ["-1/-1"]);
        assert_eq!(port_ranges("ALL", "ALL"), ["-1/-1"]);
    }

    #[test]
    fn policies_map_to_perms() {
        let set = json!({
            "Version": "3",
            "Ingress": [
                { "PolicyIndex": 0, "Protocol": "TCP", "Port": "22", "CidrBlock": "1.2.3.4/32", "Action": "ACCEPT", "PolicyDescription": "aliwf-ssh-guard" },
                { "PolicyIndex": 1, "Protocol": "", "Port": "", "ServiceTemplate": { "ServiceId": "ppm-1" }, "CidrBlock": "0.0.0.0/0", "Action": "ACCEPT" },
            ],
            "Egress": [ { "PolicyIndex": 0, "Protocol": "ALL", "Port": "ALL", "CidrBlock": "0.0.0.0/0", "Action": "DROP" } ],
        });
        let p = perms_of(&set);
        assert_eq!(p.len(), 3);
        assert_eq!(
            (
                p[0].direction.as_str(),
                p[0].port_range.as_str(),
                p[0].policy.as_str()
            ),
            ("ingress", "22/22", "accept")
        );
        assert_eq!(p[0].priority, "1");
        assert_eq!(p[1].ip_protocol, "TEMPLATE"); // 模板规则不会被误判为放行
        assert_eq!(
            (
                p[2].direction.as_str(),
                p[2].ip_protocol.as_str(),
                p[2].policy.as_str()
            ),
            ("egress", "ALL", "drop")
        );
    }

    #[test]
    fn authorization_is_stable() {
        let a = authorization(
            "AKID",
            "secret",
            "vpc.tencentcloudapi.com",
            "DescribeSecurityGroups",
            1551113065,
            "{}",
        );
        assert!(a.starts_with("TC3-HMAC-SHA256 Credential=AKID/2019-02-25/vpc/tc3_request, SignedHeaders=content-type;host;x-tc-action, Signature="));
        // 固定值由独立的 Python 实现按官方算法交叉验证得到
        assert!(a.ends_with(
            "Signature=2d0f85387aa2476448a73af93ae6cde0d322626030c0e1ffb11502ddca33735f"
        ));
        assert_ne!(
            a,
            authorization(
                "AKID",
                "other",
                "vpc.tencentcloudapi.com",
                "DescribeSecurityGroups",
                1551113065,
                "{}"
            )
        );
    }
}
