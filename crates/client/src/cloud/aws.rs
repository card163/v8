//! AWS EC2 实例与安全组：Query API（XML 响应）+ Signature V4。
//! 只支持放行规则（AWS 安全组没有拒绝规则）。

use super::aliyun::{percent_encode, valid_region};
use super::{
    hex, hmac256, instance_status, sha256_hex, Cloud, Detail, Group, Instance, Norm, Perm, Region,
    MULTI_NIC,
};
use roxmltree::{Document, Node};
use std::collections::BTreeMap;

const API_VERSION: &str = "2016-11-15";

fn endpoint(region: &str) -> String {
    if region.starts_with("cn-") {
        format!("ec2.{region}.amazonaws.com.cn")
    } else {
        format!("ec2.{region}.amazonaws.com")
    }
}

/// SigV4：由规范请求计算签名
fn signature(
    secret: &str,
    date: &str,
    amz_date: &str,
    region: &str,
    service: &str,
    canonical_request: &str,
) -> String {
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac256(&k_date, region.as_bytes());
    let k_service = hmac256(&k_region, service.as_bytes());
    let k_signing = hmac256(&k_service, b"aws4_request");
    hex(&hmac256(&k_signing, to_sign.as_bytes()))
}

fn query_string(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 调用 EC2 接口，返回 XML 文本
async fn call(
    c: &Cloud,
    region: &str,
    action: &str,
    extra: &[(String, String)],
) -> Result<String, String> {
    if !valid_region(region) {
        return Err("regionId 不合法".into());
    }
    let host = endpoint(region);
    let now = chrono::Utc::now();
    let (amz_date, date) = (
        now.format("%Y%m%dT%H%M%SZ").to_string(),
        now.format("%Y%m%d").to_string(),
    );
    let mut q: BTreeMap<String, String> = BTreeMap::new();
    q.insert("Action".into(), action.into());
    q.insert("Version".into(), API_VERSION.into());
    for (k, v) in extra {
        q.insert(k.clone(), v.clone());
    }
    let cq = query_string(&q);
    let canonical = format!(
        "GET\n/\n{cq}\nhost:{host}\nx-amz-date:{amz_date}\n\nhost;x-amz-date\n{}",
        sha256_hex(b"")
    );
    let sig = signature(&c.secret, &date, &amz_date, region, "ec2", &canonical);
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{date}/{region}/ec2/aws4_request, SignedHeaders=host;x-amz-date, Signature={sig}",
        c.id
    );
    let resp = c
        .http
        .get(format!("https://{host}/?{cq}"))
        .header("x-amz-date", amz_date)
        .header("Authorization", auth)
        .send()
        .await
        .map_err(|e| format!("网络请求失败: {e}"))?;
    let ok = resp.status().is_success();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("响应读取失败: {e}"))?;
    if !ok {
        return Err(error_of(&body));
    }
    Ok(body)
}

fn error_of(body: &str) -> String {
    if let Ok(doc) = Document::parse(body) {
        if let Some(e) = doc.descendants().find(|n| n.has_tag_name("Error")) {
            let code = text(e, "Code");
            let msg = text(e, "Message");
            if !code.is_empty() {
                return format!("{code}: {msg}");
            }
        }
    }
    format!("请求失败: {}", body.chars().take(200).collect::<String>())
}

// ---------- XML 小工具（忽略命名空间）----------
fn child<'a, 'b>(n: Node<'a, 'b>, name: &str) -> Option<Node<'a, 'b>> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

fn text(n: Node, name: &str) -> String {
    child(n, name)
        .and_then(|c| c.text())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn items<'a, 'b>(n: Node<'a, 'b>, name: &str) -> Vec<Node<'a, 'b>> {
    child(n, name)
        .map(|set| {
            set.children()
                .filter(|c| c.is_element() && c.tag_name().name() == "item")
                .collect()
        })
        .unwrap_or_default()
}

fn parse(body: &str) -> Result<Document<'_>, String> {
    Document::parse(body).map_err(|_| "响应解析失败".to_string())
}

fn region_name(id: &str) -> &str {
    match id {
        "us-east-1" => "美国东部（弗吉尼亚北部）",
        "us-east-2" => "美国东部（俄亥俄）",
        "us-west-1" => "美国西部（加利福尼亚北部）",
        "us-west-2" => "美国西部（俄勒冈）",
        "ap-east-1" => "亚太（香港）",
        "ap-south-1" => "亚太（孟买）",
        "ap-northeast-1" => "亚太（东京）",
        "ap-northeast-2" => "亚太（首尔）",
        "ap-northeast-3" => "亚太（大阪）",
        "ap-southeast-1" => "亚太（新加坡）",
        "ap-southeast-2" => "亚太（悉尼）",
        "ap-southeast-3" => "亚太（雅加达）",
        "ca-central-1" => "加拿大（中部）",
        "eu-central-1" => "欧洲（法兰克福）",
        "eu-west-1" => "欧洲（爱尔兰）",
        "eu-west-2" => "欧洲（伦敦）",
        "eu-west-3" => "欧洲（巴黎）",
        "eu-north-1" => "欧洲（斯德哥尔摩）",
        "eu-south-1" => "欧洲（米兰）",
        "me-south-1" => "中东（巴林）",
        "sa-east-1" => "南美洲（圣保罗）",
        "af-south-1" => "非洲（开普敦）",
        _ => id,
    }
}

pub async fn regions(c: &Cloud) -> Result<Vec<Region>, String> {
    let body = call(c, "us-east-1", "DescribeRegions", &[]).await?;
    let doc = parse(&body)?;
    let mut out: Vec<Region> = items(doc.root_element(), "regionInfo")
        .into_iter()
        .map(|i| {
            let id = text(i, "regionName");
            Region {
                name: format!("{}（{id}）", region_name(&id)),
                id,
            }
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn group_of(i: Node) -> Group {
    Group {
        id: text(i, "groupId"),
        name: text(i, "groupName"),
        description: text(i, "groupDescription"),
        vpc_id: text(i, "vpcId"),
        kind: String::new(),
    }
}

pub async fn groups(c: &Cloud, region: &str) -> Result<Vec<Group>, String> {
    let mut out = vec![];
    let mut token = String::new();
    for _ in 0..20 {
        let mut p = vec![("MaxResults".to_string(), "100".to_string())];
        if !token.is_empty() {
            p.push(("NextToken".into(), token.clone()));
        }
        let body = call(c, region, "DescribeSecurityGroups", &p).await?;
        let doc = parse(&body)?;
        out.extend(
            items(doc.root_element(), "securityGroupInfo")
                .into_iter()
                .map(group_of),
        );
        token = text(doc.root_element(), "nextToken");
        if token.is_empty() {
            break;
        }
    }
    Ok(out)
}

fn proto_of(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "-1" | "all" => "ALL".into(),
        "47" => "GRE".into(),
        other => other.to_uppercase(),
    }
}

fn perm_of(i: Node) -> Perm {
    let proto = proto_of(&text(i, "ipProtocol"));
    let port_range = if proto == "TCP" || proto == "UDP" {
        let (a, b) = (text(i, "fromPort"), text(i, "toPort"));
        format!("{a}/{b}")
    } else {
        "-1/-1".into()
    };
    let cidr = [text(i, "cidrIpv4"), text(i, "cidrIpv6")]
        .into_iter()
        .find(|x| !x.is_empty())
        .or_else(|| {
            let pl = text(i, "prefixListId");
            let sg = child(i, "referencedGroupInfo")
                .map(|g| text(g, "groupId"))
                .unwrap_or_default();
            if !pl.is_empty() {
                Some(format!("前缀列表:{pl}"))
            } else if !sg.is_empty() {
                Some(format!("安全组:{sg}"))
            } else {
                None
            }
        });
    Perm {
        rule_id: text(i, "securityGroupRuleId"),
        direction: if text(i, "isEgress") == "true" {
            "egress"
        } else {
            "ingress"
        }
        .into(),
        ip_protocol: proto,
        port_range,
        policy: "accept".into(),
        priority: String::new(),
        nic_type: String::new(),
        description: text(i, "description"),
        cidr: cidr.unwrap_or_default(),
    }
}

pub async fn detail(c: &Cloud, region: &str, id: &str) -> Result<Detail, String> {
    let body = call(
        c,
        region,
        "DescribeSecurityGroups",
        &[("GroupId.1".to_string(), id.to_string())],
    )
    .await?;
    let doc = parse(&body)?;
    let head = items(doc.root_element(), "securityGroupInfo")
        .into_iter()
        .next()
        .map(group_of)
        .ok_or("安全组不存在")?;

    let mut perms = vec![];
    let mut token = String::new();
    for _ in 0..20 {
        let mut p = vec![
            ("Filter.1.Name".to_string(), "group-id".to_string()),
            ("Filter.1.Value.1".to_string(), id.to_string()),
            ("MaxResults".to_string(), "1000".to_string()),
        ];
        if !token.is_empty() {
            p.push(("NextToken".into(), token.clone()));
        }
        let body = call(c, region, "DescribeSecurityGroupRules", &p).await?;
        let doc = parse(&body)?;
        perms.extend(
            items(doc.root_element(), "securityGroupRuleSet")
                .into_iter()
                .map(perm_of),
        );
        token = text(doc.root_element(), "nextToken");
        if token.is_empty() {
            break;
        }
    }
    Ok(Detail {
        id: head.id,
        name: head.name,
        description: head.description,
        vpc_id: head.vpc_id,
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
    let mut p = vec![
        (
            "GroupName".to_string(),
            name.chars().take(255).collect::<String>(),
        ),
        // AWS 要求描述必填
        (
            "GroupDescription".to_string(),
            if desc.trim().is_empty() { name } else { desc }
                .chars()
                .take(255)
                .collect(),
        ),
    ];
    if !vpc.trim().is_empty() {
        p.push(("VpcId".into(), vpc.trim().to_string()));
    }
    let body = call(c, region, "CreateSecurityGroup", &p).await?;
    let doc = parse(&body)?;
    Ok(text(doc.root_element(), "groupId"))
}

pub async fn delete_group(c: &Cloud, region: &str, id: &str) -> Result<(), String> {
    call(
        c,
        region,
        "DeleteSecurityGroup",
        &[("GroupId".to_string(), id.to_string())],
    )
    .await
    .map(|_| ())
}

fn instance_of(i: Node) -> Instance {
    let name = items(i, "tagSet")
        .into_iter()
        .find(|t| text(*t, "key") == "Name")
        .map(|t| text(t, "value"))
        .unwrap_or_default();
    let one = |tag: &str| {
        Some(text(i, tag))
            .filter(|x| !x.is_empty())
            .into_iter()
            .collect::<Vec<_>>()
    };
    Instance {
        id: text(i, "instanceId"),
        name,
        status: instance_status(
            &child(i, "instanceState")
                .map(|s| text(s, "name"))
                .unwrap_or_default(),
        ),
        public_ips: one("ipAddress"),
        private_ips: one("privateIpAddress"),
        vpc_id: text(i, "vpcId"),
        group_ids: items(i, "groupSet")
            .into_iter()
            .map(|g| text(g, "groupId"))
            .collect(),
        locked: if items(i, "networkInterfaceSet").len() > 1 {
            MULTI_NIC.into()
        } else {
            String::new()
        },
    }
}

fn instances_of(root: Node) -> Vec<Instance> {
    items(root, "reservationSet")
        .into_iter()
        .flat_map(|r| items(r, "instancesSet"))
        .map(instance_of)
        .filter(|i| i.status != "terminated") // 已终止的实例会保留一段时间，不再可操作
        .collect()
}

pub async fn instances(c: &Cloud, region: &str) -> Result<Vec<Instance>, String> {
    let mut out = vec![];
    let mut token = String::new();
    for _ in 0..20 {
        let mut p = vec![("MaxResults".to_string(), "100".to_string())];
        if !token.is_empty() {
            p.push(("NextToken".into(), token.clone()));
        }
        let body = call(c, region, "DescribeInstances", &p).await?;
        let doc = parse(&body)?;
        out.extend(instances_of(doc.root_element()));
        token = text(doc.root_element(), "nextToken");
        if token.is_empty() {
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
    let mut p = vec![("InstanceId".to_string(), instance.to_string())];
    p.extend(
        ids.iter()
            .enumerate()
            .map(|(i, id)| (format!("GroupId.{}", i + 1), id.clone())),
    );
    call(c, region, "ModifyInstanceAttribute", &p)
        .await
        .map(|_| ())
}

fn proto_param(n: &Norm) -> String {
    match n.proto.as_str() {
        "ALL" => "-1".into(),
        "GRE" => "47".into(),
        other => other.to_lowercase(),
    }
}

pub async fn add(c: &Cloud, region: &str, id: &str, n: &Norm) -> Result<(), String> {
    let mut p = vec![
        ("GroupId".to_string(), id.to_string()),
        ("IpPermissions.1.IpProtocol".to_string(), proto_param(n)),
    ];
    if n.has_ports() {
        p.push(("IpPermissions.1.FromPort".into(), n.from.to_string()));
        p.push(("IpPermissions.1.ToPort".into(), n.to.to_string()));
    } else if n.proto == "ICMP" {
        p.push(("IpPermissions.1.FromPort".into(), "-1".into()));
        p.push(("IpPermissions.1.ToPort".into(), "-1".into()));
    }
    let (range, key) = if n.v6 {
        ("Ipv6Ranges", "CidrIpv6")
    } else {
        ("IpRanges", "CidrIp")
    };
    p.push((format!("IpPermissions.1.{range}.1.{key}"), n.cidr.clone()));
    if !n.desc.is_empty() {
        p.push((
            format!("IpPermissions.1.{range}.1.Description"),
            n.desc.clone(),
        ));
    }
    let action = if n.egress {
        "AuthorizeSecurityGroupEgress"
    } else {
        "AuthorizeSecurityGroupIngress"
    };
    call(c, region, action, &p).await.map(|_| ())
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
    let action = if n.egress {
        "RevokeSecurityGroupEgress"
    } else {
        "RevokeSecurityGroupIngress"
    };
    call(
        c,
        region,
        action,
        &[
            ("GroupId".to_string(), id.to_string()),
            ("SecurityGroupRuleId.1".to_string(), rule_id),
        ],
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS 文档中的 SigV4 官方示例（IAM ListUsers）
    #[test]
    fn sigv4_matches_aws_documentation_example() {
        let canonical = "GET\n/\nAction=ListUsers&Version=2010-05-08\ncontent-type:application/x-www-form-urlencoded; charset=utf-8\nhost:iam.amazonaws.com\nx-amz-date:20150830T123600Z\n\ncontent-type;host;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let sig = signature(
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "20150830",
            "20150830T123600Z",
            "us-east-1",
            "iam",
            canonical,
        );
        assert_eq!(
            sig,
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn parses_rules_xml() {
        let xml = r#"<DescribeSecurityGroupRulesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
          <securityGroupRuleSet>
            <item><securityGroupRuleId>sgr-1</securityGroupRuleId><isEgress>false</isEgress><ipProtocol>tcp</ipProtocol>
              <fromPort>22</fromPort><toPort>22</toPort><cidrIpv4>1.2.3.4/32</cidrIpv4><description>aliwf-ssh-guard</description></item>
            <item><securityGroupRuleId>sgr-2</securityGroupRuleId><isEgress>true</isEgress><ipProtocol>-1</ipProtocol>
              <fromPort>-1</fromPort><toPort>-1</toPort><cidrIpv4>0.0.0.0/0</cidrIpv4></item>
            <item><securityGroupRuleId>sgr-3</securityGroupRuleId><isEgress>false</isEgress><ipProtocol>tcp</ipProtocol>
              <fromPort>443</fromPort><toPort>443</toPort><referencedGroupInfo><groupId>sg-9</groupId></referencedGroupInfo></item>
          </securityGroupRuleSet></DescribeSecurityGroupRulesResponse>"#;
        let doc = Document::parse(xml).unwrap();
        let p: Vec<Perm> = items(doc.root_element(), "securityGroupRuleSet")
            .into_iter()
            .map(perm_of)
            .collect();
        assert_eq!(
            (
                p[0].direction.as_str(),
                p[0].ip_protocol.as_str(),
                p[0].port_range.as_str()
            ),
            ("ingress", "TCP", "22/22")
        );
        assert_eq!(p[0].description, "aliwf-ssh-guard");
        assert_eq!(
            (
                p[1].direction.as_str(),
                p[1].ip_protocol.as_str(),
                p[1].port_range.as_str()
            ),
            ("egress", "ALL", "-1/-1")
        );
        assert_eq!(p[2].cidr, "安全组:sg-9");
    }

    #[test]
    fn parses_instances_xml() {
        let xml = r#"<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><reservationSet><item><instancesSet>
          <item><instanceId>i-1</instanceId><instanceState><code>16</code><name>running</name></instanceState>
            <privateIpAddress>10.0.0.2</privateIpAddress><ipAddress>8.8.8.8</ipAddress><vpcId>vpc-1</vpcId>
            <groupSet><item><groupId>sg-1</groupId></item><item><groupId>sg-2</groupId></item></groupSet>
            <tagSet><item><key>Name</key><value>web</value></item></tagSet>
            <networkInterfaceSet><item/></networkInterfaceSet></item>
          <item><instanceId>i-2</instanceId><instanceState><name>stopped</name></instanceState>
            <networkInterfaceSet><item/><item/></networkInterfaceSet></item>
          <item><instanceId>i-3</instanceId><instanceState><name>terminated</name></instanceState></item>
        </instancesSet></item></reservationSet></DescribeInstancesResponse>"#;
        let doc = Document::parse(xml).unwrap();
        let v = instances_of(doc.root_element());
        assert_eq!(v.len(), 2);
        assert_eq!(
            (
                v[0].name.as_str(),
                v[0].status.as_str(),
                v[0].locked.as_str()
            ),
            ("web", "running", "")
        );
        assert_eq!(v[0].group_ids, ["sg-1", "sg-2"]);
        assert_eq!(v[0].public_ips, ["8.8.8.8"]);
        assert_eq!(v[1].locked, MULTI_NIC);
    }

    #[test]
    fn parses_error_xml() {
        let xml = "<Response><Errors><Error><Code>UnauthorizedOperation</Code><Message>denied</Message></Error></Errors></Response>";
        assert_eq!(error_of(xml), "UnauthorizedOperation: denied");
    }
}
