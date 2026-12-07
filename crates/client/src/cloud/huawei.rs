//! 华为云（国内站 / 国际站）：ECS 云服务器与 VPC 安全组接口（v1），签名方式 SDK-HMAC-SHA256（AK/SK）。
//! VPC 接口路径里需要项目 ID（project_id），按区域通过 IAM 查询并缓存。
//! v1 接口只有放行规则，不支持拒绝规则与优先级。

use super::aliyun::{percent_encode, valid_region};
use super::{
    hex, hmac256, instance_status, sha256_hex, Cloud, Detail, Group, Instance, Norm, Perm, Region,
    MULTI_NIC,
};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

fn vpc_host(region: &str) -> String {
    format!("vpc.{region}.myhuaweicloud.com")
}

fn iam_host(c: &Cloud) -> &'static str {
    if c.provider.intl() {
        "iam.ap-southeast-1.myhuaweicloud.com"
    } else {
        "iam.myhuaweicloud.com"
    }
}

fn canonical_query(q: &BTreeMap<String, String>) -> String {
    q.iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 计算 Authorization 头；规范 URI 必须以 / 结尾
#[allow(clippy::too_many_arguments)]
fn authorization(
    id: &str,
    secret: &str,
    method: &str,
    host: &str,
    path: &str,
    cq: &str,
    body: &[u8],
    sdk_date: &str,
) -> String {
    let mut uri = path
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/");
    if !uri.ends_with('/') {
        uri.push('/');
    }
    let canonical = format!(
        "{method}\n{uri}\n{cq}\nhost:{host}\nx-sdk-date:{sdk_date}\n\nhost;x-sdk-date\n{}",
        sha256_hex(body)
    );
    let to_sign = format!(
        "SDK-HMAC-SHA256\n{sdk_date}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let sig = hex(&hmac256(secret.as_bytes(), to_sign.as_bytes()));
    format!("SDK-HMAC-SHA256 Access={id}, SignedHeaders=host;x-sdk-date, Signature={sig}")
}

fn error_of(status: u16, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let pick = |c: &[&Value], m: &[&Value]| -> Option<String> {
        let code = c.iter().find_map(|x| x.as_str())?;
        let msg = m.iter().find_map(|x| x.as_str()).unwrap_or("");
        Some(format!("{code}: {msg}"))
    };
    pick(
        &[&v["error_code"], &v["code"], &v["error"]["code"]],
        &[&v["error_msg"], &v["message"], &v["error"]["message"]],
    )
    .or_else(|| {
        pick(
            &[&v["NeutronError"]["type"]],
            &[&v["NeutronError"]["message"]],
        )
    })
    .unwrap_or_else(|| {
        format!(
            "HTTP {status}: {}",
            body.chars().take(200).collect::<String>()
        )
    })
}

async fn send(
    c: &Cloud,
    method: Method,
    host: &str,
    path: &str,
    query: &[(&str, String)],
    body: Option<Value>,
) -> Result<Value, String> {
    let q: BTreeMap<String, String> = query
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    let cq = canonical_query(&q);
    let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let sdk_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let auth = authorization(
        &c.id,
        &c.secret,
        method.as_str(),
        host,
        path,
        &cq,
        &bytes,
        &sdk_date,
    );
    let url = if cq.is_empty() {
        format!("https://{host}{path}")
    } else {
        format!("https://{host}{path}?{cq}")
    };
    let mut req = c
        .http
        .request(method, url)
        .header("X-Sdk-Date", sdk_date)
        .header("Authorization", auth);
    if !bytes.is_empty() {
        req = req
            .header("Content-Type", "application/json;charset=utf-8")
            .body(bytes);
    }
    let resp = req.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("响应读取失败: {e}"))?;
    if !status.is_success() {
        return Err(error_of(status.as_u16(), &text));
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn project_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// 区域对应的项目 ID（VPC 接口路径需要）
async fn project_id(c: &Cloud, region: &str) -> Result<String, String> {
    if !valid_region(region) {
        return Err("regionId 不合法".into());
    }
    let key = format!("{}:{}:{region}", c.provider.id(), c.id);
    if let Some(p) = project_cache().lock().unwrap().get(&key) {
        return Ok(p.clone());
    }
    let r = send(
        c,
        Method::GET,
        iam_host(c),
        "/v3/projects",
        &[("name", region.to_string())],
        None,
    )
    .await?;
    let id = r["projects"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|p| p["name"].as_str() == Some(region))
                .or_else(|| a.first())
        })
        .and_then(|p| p["id"].as_str())
        .map(String::from)
        .ok_or_else(|| {
            format!("该账号在 {region} 区域没有项目（区域未开通，或缺少 iam:projects:list 权限）")
        })?;
    project_cache().lock().unwrap().insert(key, id.clone());
    Ok(id)
}

pub async fn regions(c: &Cloud) -> Result<Vec<Region>, String> {
    // 先用 IAM 校验 AK/SK 是否有效
    let probe = if c.provider.intl() {
        "ap-southeast-1"
    } else {
        "cn-north-4"
    };
    project_id(c, probe).await?;
    let list: &[(&str, &str)] = if c.provider.intl() {
        &[
            ("ap-southeast-1", "中国-香港"),
            ("ap-southeast-2", "亚太-曼谷"),
            ("ap-southeast-3", "亚太-新加坡"),
            ("ap-southeast-4", "亚太-雅加达"),
            ("af-south-1", "非洲-约翰内斯堡"),
            ("la-south-2", "拉美-圣地亚哥"),
            ("sa-brazil-1", "拉美-圣保罗一"),
            ("na-mexico-1", "拉美-墨西哥城一"),
            ("la-north-2", "拉美-墨西哥城二"),
            ("tr-west-1", "土耳其-伊斯坦布尔"),
            ("me-east-1", "中东-利雅得"),
            ("ae-ad-1", "中东-阿布扎比"),
        ]
    } else {
        &[
            ("cn-north-4", "华北-北京四"),
            ("cn-north-1", "华北-北京一"),
            ("cn-north-9", "华北-乌兰察布一"),
            ("cn-east-3", "华东-上海一"),
            ("cn-east-2", "华东-上海二"),
            ("cn-east-5", "华东-青岛"),
            ("cn-south-1", "华南-广州"),
            ("cn-south-2", "华南-深圳"),
            ("cn-southwest-2", "西南-贵阳一"),
            ("ap-southeast-1", "中国-香港"),
            ("ap-southeast-2", "亚太-曼谷"),
            ("ap-southeast-3", "亚太-新加坡"),
            ("af-south-1", "非洲-约翰内斯堡"),
            ("la-south-2", "拉美-圣地亚哥"),
            ("sa-brazil-1", "拉美-圣保罗一"),
            ("la-north-2", "拉美-墨西哥城二"),
            ("tr-west-1", "土耳其-伊斯坦布尔"),
        ]
    };
    Ok(list
        .iter()
        .map(|(id, name)| Region {
            id: id.to_string(),
            name: format!("{name}（{id}）"),
        })
        .collect())
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn group_of(g: &Value) -> Group {
    Group {
        id: s(&g["id"]),
        name: s(&g["name"]),
        description: s(&g["description"]),
        vpc_id: s(&g["vpc_id"]),
        kind: String::new(),
    }
}

pub async fn groups(c: &Cloud, region: &str) -> Result<Vec<Group>, String> {
    let pid = project_id(c, region).await?;
    let path = format!("/v1/{pid}/security-groups");
    let mut out: Vec<Group> = vec![];
    let mut marker = String::new();
    for _ in 0..50 {
        let mut q = vec![("limit", "100".to_string())];
        if !marker.is_empty() {
            q.push(("marker", marker.clone()));
        }
        let r = send(c, Method::GET, &vpc_host(region), &path, &q, None).await?;
        let items = r["security_groups"].as_array().cloned().unwrap_or_default();
        out.extend(items.iter().map(group_of));
        match items.last() {
            Some(last) if items.len() >= 100 => marker = s(&last["id"]),
            _ => break,
        }
    }
    Ok(out)
}

fn perm_of(r: &Value) -> Perm {
    let proto = match r["protocol"].as_str().unwrap_or("").to_uppercase().as_str() {
        "" => "ALL".to_string(),
        other => other.to_string(),
    };
    let (min, max) = (r["port_range_min"].as_i64(), r["port_range_max"].as_i64());
    let port_range = if proto == "TCP" || proto == "UDP" {
        match (min, max) {
            (None, None) => "1/65535".to_string(),
            (a, b) => format!("{}/{}", a.or(b).unwrap_or(1), b.or(a).unwrap_or(65535)),
        }
    } else {
        "-1/-1".to_string()
    };
    let cidr = [s(&r["remote_ip_prefix"])]
        .into_iter()
        .find(|x| !x.is_empty())
        .or_else(|| {
            Some(s(&r["remote_group_id"]))
                .filter(|x| !x.is_empty())
                .map(|x| format!("安全组:{x}"))
        })
        .or_else(|| {
            Some(s(&r["remote_address_group_id"]))
                .filter(|x| !x.is_empty())
                .map(|x| format!("地址组:{x}"))
        })
        .unwrap_or_default();
    Perm {
        rule_id: s(&r["id"]),
        direction: s(&r["direction"]).to_lowercase(),
        ip_protocol: proto,
        port_range,
        policy: "accept".into(),
        priority: String::new(),
        nic_type: String::new(),
        description: s(&r["description"]),
        cidr,
    }
}

pub async fn detail(c: &Cloud, region: &str, id: &str) -> Result<Detail, String> {
    let pid = project_id(c, region).await?;
    let r = send(
        c,
        Method::GET,
        &vpc_host(region),
        &format!("/v1/{pid}/security-groups/{id}"),
        &[],
        None,
    )
    .await?;
    let g = &r["security_group"];
    let rules = g["security_group_rules"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let head = group_of(g);
    Ok(Detail {
        id: if head.id.is_empty() {
            id.to_string()
        } else {
            head.id
        },
        name: head.name,
        description: head.description,
        vpc_id: head.vpc_id,
        permissions: rules.iter().map(perm_of).collect(),
    })
}

pub async fn create_group(
    c: &Cloud,
    region: &str,
    name: &str,
    desc: &str,
) -> Result<String, String> {
    let pid = project_id(c, region).await?;
    let mut g = json!({ "name": name.chars().take(64).collect::<String>() });
    if !desc.trim().is_empty() {
        g["description"] = json!(desc.chars().take(255).collect::<String>());
    }
    let r = send(
        c,
        Method::POST,
        &vpc_host(region),
        &format!("/v1/{pid}/security-groups"),
        &[],
        Some(json!({ "security_group": g })),
    )
    .await?;
    Ok(s(&r["security_group"]["id"]))
}

pub async fn delete_group(c: &Cloud, region: &str, id: &str) -> Result<(), String> {
    let pid = project_id(c, region).await?;
    send(
        c,
        Method::DELETE,
        &vpc_host(region),
        &format!("/v1/{pid}/security-groups/{id}"),
        &[],
        None,
    )
    .await
    .map(|_| ())
}

/// 全部网卡端口（安全组绑定在端口上）；`device` 非空时只查该云服务器的端口
async fn ports(c: &Cloud, region: &str, device: Option<&str>) -> Result<Vec<Value>, String> {
    let pid = project_id(c, region).await?;
    let path = format!("/v1/{pid}/ports");
    let mut out: Vec<Value> = vec![];
    let mut marker = String::new();
    for _ in 0..50 {
        let mut q = vec![("limit", "100".to_string())];
        if let Some(d) = device {
            q.push(("device_id", d.to_string()));
        }
        if !marker.is_empty() {
            q.push(("marker", marker.clone()));
        }
        let r = send(c, Method::GET, &vpc_host(region), &path, &q, None).await?;
        let items = r["ports"].as_array().cloned().unwrap_or_default();
        let next = items
            .last()
            .map(|p| s(&p["id"]))
            .filter(|_| items.len() >= 100);
        out.extend(items);
        match next {
            Some(m) => marker = m,
            None => break,
        }
    }
    Ok(out)
}

/// 属于某台云服务器的网卡端口
fn ports_of<'a>(ports: &'a [Value], server: &str) -> Vec<&'a Value> {
    ports
        .iter()
        .filter(|p| {
            p["device_id"].as_str() == Some(server)
                && p["device_owner"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("compute:")
        })
        .collect()
}

fn instance_of(server: &Value, all_ports: &[Value]) -> Instance {
    let id = s(&server["id"]);
    let nics = ports_of(all_ports, &id);
    let (mut public_ips, mut private_ips) = (vec![], vec![]);
    for a in server["addresses"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(Value::as_array)
        .flatten()
    {
        let ip = s(&a["addr"]);
        if a["OS-EXT-IPS:type"].as_str() == Some("floating") {
            public_ips.push(ip)
        } else {
            private_ips.push(ip)
        }
    }
    let mut group_ids: Vec<String> = vec![];
    for g in nics
        .iter()
        .filter_map(|p| p["security_groups"].as_array())
        .flatten()
        .map(s)
    {
        if !g.is_empty() && !group_ids.contains(&g) {
            group_ids.push(g);
        }
    }
    let locked = match nics.len() {
        0 => "没有查到该实例的网卡，无法修改安全组".into(),
        1 => String::new(),
        _ => MULTI_NIC.into(),
    };
    Instance {
        name: s(&server["name"]),
        status: instance_status(&s(&server["status"])),
        public_ips,
        private_ips,
        vpc_id: s(&server["metadata"]["vpc_id"]),
        group_ids,
        locked,
        id,
    }
}

pub async fn instances(c: &Cloud, region: &str) -> Result<Vec<Instance>, String> {
    let pid = project_id(c, region).await?;
    let host = format!("ecs.{region}.myhuaweicloud.com");
    let path = format!("/v1/{pid}/cloudservers/detail");
    let mut servers: Vec<Value> = vec![];
    // 该接口的 offset 是从 1 开始的页码
    for page in 1..=20 {
        let q = [("limit", "100".to_string()), ("offset", page.to_string())];
        let r = send(c, Method::GET, &host, &path, &q, None).await?;
        let items = r["servers"].as_array().cloned().unwrap_or_default();
        let n = items.len();
        servers.extend(items);
        if n < 100 {
            break;
        }
    }
    if servers.is_empty() {
        return Ok(vec![]);
    }
    let all_ports = ports(c, region, None).await?;
    Ok(servers.iter().map(|x| instance_of(x, &all_ports)).collect())
}

pub async fn set_instance_groups(
    c: &Cloud,
    region: &str,
    instance: &str,
    ids: &[String],
) -> Result<(), String> {
    let found = ports(c, region, Some(instance)).await?;
    let nics = ports_of(&found, instance);
    let port = match nics.as_slice() {
        [p] => s(&p["id"]),
        [] => return Err("没有查到该实例的网卡".into()),
        _ => return Err(MULTI_NIC.into()),
    };
    let pid = project_id(c, region).await?;
    let body = json!({ "port": { "security_groups": ids } });
    send(
        c,
        Method::PUT,
        &vpc_host(region),
        &format!("/v1/{pid}/ports/{port}"),
        &[],
        Some(body),
    )
    .await
    .map(|_| ())
}

fn rule_body(id: &str, n: &Norm) -> Value {
    let mut r = json!({
        "security_group_id": id,
        "direction": if n.egress { "egress" } else { "ingress" },
        "ethertype": if n.v6 { "IPv6" } else { "IPv4" },
        "remote_ip_prefix": n.cidr,
    });
    if n.proto != "ALL" {
        r["protocol"] = json!(n.proto.to_lowercase());
    }
    if n.has_ports() {
        r["port_range_min"] = json!(n.from);
        r["port_range_max"] = json!(n.to);
    }
    if !n.desc.is_empty() {
        r["description"] = json!(n.desc);
    }
    json!({ "security_group_rule": r })
}

pub async fn add(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let pid = project_id(c, region).await?;
    send(
        c,
        Method::POST,
        &vpc_host(region),
        &format!("/v1/{pid}/security-group-rules"),
        &[],
        Some(rule_body(id, n)),
    )
    .await
    .map(|_| ())
}

pub async fn revoke(
    c: &Cloud,
    region: &str,
    id: &str,
    n: &Norm,
    rule_id: Option<&str>,
) -> Result<(), String> {
    let rule_id = match rule_id {
        Some(r) => r.to_string(),
        None => detail(c, region, id)
            .await?
            .permissions
            .iter()
            .find(|p| p.matches(n))
            .map(|p| p.rule_id.clone())
            .ok_or("未找到匹配的规则，可能已被删除")?,
    };
    let pid = project_id(c, region).await?;
    send(
        c,
        Method::DELETE,
        &vpc_host(region),
        &format!("/v1/{pid}/security-group-rules/{rule_id}"),
        &[],
        None,
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_shape_and_sensitivity() {
        let a = authorization(
            "AK",
            "SK",
            "GET",
            "vpc.cn-north-4.myhuaweicloud.com",
            "/v1/pid/security-groups",
            "limit=100",
            b"",
            "20260101T000000Z",
        );
        assert!(
            a.starts_with("SDK-HMAC-SHA256 Access=AK, SignedHeaders=host;x-sdk-date, Signature=")
        );
        let b = authorization(
            "AK",
            "SK",
            "GET",
            "vpc.cn-north-4.myhuaweicloud.com",
            "/v1/pid/security-groups/",
            "limit=100",
            b"",
            "20260101T000000Z",
        );
        assert_eq!(a, b); // 规范 URI 统一以 / 结尾
                          // 固定值由独立的 Python 实现按官方算法交叉验证得到
        assert!(a.ends_with(
            "Signature=bb4a0c6f6deb36cbd1b76b0635b9cc0c0f7b22dd931c1533010f3a94197fd43e"
        ));
        assert_ne!(
            a,
            authorization(
                "AK",
                "SK2",
                "GET",
                "vpc.cn-north-4.myhuaweicloud.com",
                "/v1/pid/security-groups",
                "limit=100",
                b"",
                "20260101T000000Z"
            )
        );
    }

    #[test]
    fn rules_map_to_perms() {
        let tcp = perm_of(
            &json!({"id":"r1","direction":"ingress","protocol":"tcp","port_range_min":22,"port_range_max":22,"remote_ip_prefix":"1.2.3.4/32","description":"aliwf-ssh-guard"}),
        );
        assert_eq!(
            (
                tcp.ip_protocol.as_str(),
                tcp.port_range.as_str(),
                tcp.cidr.as_str()
            ),
            ("TCP", "22/22", "1.2.3.4/32")
        );
        let any = perm_of(
            &json!({"id":"r2","direction":"egress","protocol":null,"remote_ip_prefix":"0.0.0.0/0"}),
        );
        assert_eq!(
            (
                any.direction.as_str(),
                any.ip_protocol.as_str(),
                any.port_range.as_str()
            ),
            ("egress", "ALL", "-1/-1")
        );
        let grp = perm_of(
            &json!({"id":"r3","direction":"ingress","protocol":"tcp","remote_group_id":"sg-1"}),
        );
        assert_eq!(
            (grp.port_range.as_str(), grp.cidr.as_str()),
            ("1/65535", "安全组:sg-1")
        );
    }

    #[test]
    fn instances_join_ports() {
        let server = json!({ "id": "s1", "name": "web", "status": "ACTIVE", "metadata": { "vpc_id": "v1" },
            "addresses": { "v1": [ { "addr": "10.0.0.2", "OS-EXT-IPS:type": "fixed" }, { "addr": "8.8.8.8", "OS-EXT-IPS:type": "floating" } ] } });
        let mut ports = vec![
            json!({ "id": "p1", "device_id": "s1", "device_owner": "compute:az1", "security_groups": ["sg-1"] }),
            json!({ "id": "p2", "device_id": "other", "device_owner": "compute:az1", "security_groups": ["sg-9"] }),
        ];
        let i = instance_of(&server, &ports);
        assert_eq!((i.status.as_str(), i.locked.as_str()), ("running", ""));
        assert_eq!(
            (i.public_ips, i.private_ips),
            (vec!["8.8.8.8".to_string()], vec!["10.0.0.2".to_string()])
        );
        assert_eq!(i.group_ids, ["sg-1"]);
        ports.push(json!({ "id": "p3", "device_id": "s1", "device_owner": "compute:az1", "security_groups": ["sg-1", "sg-2"] }));
        let multi = instance_of(&server, &ports);
        assert_eq!(multi.locked, MULTI_NIC);
        assert_eq!(multi.group_ids, ["sg-1", "sg-2"]);
    }

    #[test]
    fn error_shapes() {
        assert_eq!(
            error_of(403, r#"{"error_code":"APIGW.0301","error_msg":"bad sig"}"#),
            "APIGW.0301: bad sig"
        );
        assert_eq!(
            error_of(400, r#"{"NeutronError":{"type":"X","message":"m"}}"#),
            "X: m"
        );
        assert!(error_of(500, "oops").starts_with("HTTP 500"));
    }
}
