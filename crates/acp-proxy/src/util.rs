//! 小工具：查询串解析、令牌比较、来源地址白名单、随机令牌。

use std::net::IpAddr;

/// 取查询串里的一个参数并做百分号解码（`+` 视为空格），与 V8 的 ACP 代理保持一致
pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or_default();
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 按内容比较令牌，耗时不随首个不同字节的位置变化
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// 32 个十六进制字符的随机令牌（读系统随机源）
pub fn random_token() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("cannot read /dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 允许连接的来源网段
#[derive(Debug, Clone, PartialEq)]
pub struct Cidr {
    net: u128,
    mask: u128,
    v4: bool,
}

impl Cidr {
    /// `1.2.3.4`、`10.0.0.0/8`、`fd00::/8` 等
    pub fn parse(s: &str) -> Result<Cidr, String> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let ip: IpAddr = addr.parse().map_err(|_| format!("bad address: {s}"))?;
        let (v4, bits, value) = match ip {
            IpAddr::V4(v) => (true, 32u32, u128::from(u32::from(v))),
            IpAddr::V6(v) => (false, 128u32, u128::from(v)),
        };
        let prefix = match prefix {
            Some(p) => p.parse::<u32>().map_err(|_| format!("bad prefix: {s}"))?,
            None => bits,
        };
        if prefix > bits {
            return Err(format!("prefix too long: {s}"));
        }
        let all = if v4 { 0xFFFF_FFFFu128 } else { u128::MAX };
        let mask = if prefix == 0 {
            0
        } else {
            (all << (bits - prefix)) & all
        };
        Ok(Cidr {
            net: value & mask,
            mask,
            v4,
        })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (ip.to_canonical(), self.v4) {
            (IpAddr::V4(v), true) => u128::from(u32::from(v)) & self.mask == self.net,
            (IpAddr::V6(v), false) => u128::from(v) & self.mask == self.net,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_decoded() {
        assert_eq!(
            query_param("token=a%20b&agent=Claude+Code", "token").as_deref(),
            Some("a b")
        );
        assert_eq!(
            query_param("token=a%20b&agent=Claude+Code", "agent").as_deref(),
            Some("Claude Code")
        );
        assert_eq!(query_param("x=1", "token"), None);
    }

    #[test]
    fn tokens_compare_by_content() {
        assert!(same_token("abcdef", "abcdef"));
        assert!(!same_token("abcdef", "abcdeg"));
        assert!(!same_token("abc", "abcdef"));
    }

    #[test]
    fn cidr_matching() {
        let net = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(net.contains("10.20.30.40".parse().unwrap()));
        assert!(!net.contains("11.0.0.1".parse().unwrap()));
        assert!(!net.contains("fd00::1".parse().unwrap()));
        let one = Cidr::parse("1.2.3.4").unwrap();
        assert!(one.contains("1.2.3.4".parse().unwrap()));
        assert!(!one.contains("1.2.3.5".parse().unwrap()));
        let v6 = Cidr::parse("fd00::/8").unwrap();
        assert!(v6.contains("fd12::1".parse().unwrap()));
        // IPv4 映射的 IPv6 来源按 IPv4 比较
        assert!(net.contains("::ffff:10.1.1.1".parse().unwrap()));
        assert!(Cidr::parse("0.0.0.0/0")
            .unwrap()
            .contains("8.8.8.8".parse().unwrap()));
        assert!(Cidr::parse("10.0.0.0/33").is_err());
        assert!(Cidr::parse("nope").is_err());
    }

    #[test]
    fn random_tokens_differ() {
        assert_ne!(random_token(), random_token());
        assert_eq!(random_token().len(), 32);
    }
}
