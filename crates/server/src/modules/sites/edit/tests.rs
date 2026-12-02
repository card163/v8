use super::*;
use crate::modules::sites::{detail_of, summarize};
use std::path::Path;

const STATIC: &str = "# 由 opsd 生成\nserver {\n    listen 80;\n    listen [::]:80;\n    server_name a.test;\n\n    root /var/www/a;\n    index index.html index.htm;\n\n    location / {\n        try_files $uri $uri/ =404;\n    }\n}\n";

const CERTBOT: &str = "server {\n    server_name a.test;\n    root /var/www/a;\n    location / {\n        proxy_pass http://127.0.0.1:3000;\n        proxy_set_header Host $host; # 手写\n    }\n\n    listen 443 ssl; # managed by Certbot\n    ssl_certificate /etc/letsencrypt/live/a.test/fullchain.pem; # managed by Certbot\n    ssl_certificate_key /etc/letsencrypt/live/a.test/privkey.pem; # managed by Certbot\n    include /etc/letsencrypt/options-ssl-nginx.conf; # managed by Certbot\n    ssl_dhparam /etc/letsencrypt/ssl-dhparams.pem; # managed by Certbot\n}\nserver {\n    if ($host = a.test) {\n        return 301 https://$host$request_uri;\n    } # managed by Certbot\n\n    listen 80;\n    server_name a.test;\n    return 404; # managed by Certbot\n}\n";

fn change(text: &str, c: SiteChange) -> String {
    apply(text, &c).unwrap()
}

fn detail(text: &str) -> ops_proto::SiteDetail {
    detail_of(Path::new("/etc/nginx/a"), Some(true), text.to_string()).unwrap()
}

fn ssl_on(force_https: bool) -> SiteChange {
    SiteChange::Ssl(Some(SslSetting {
        cert_path: "/etc/ssl/x/fullchain.pem".into(),
        key_path: "/etc/ssl/x/privkey.pem".into(),
        force_https,
    }))
}

#[test]
fn domains_and_directory() {
    let text = change(
        CERTBOT,
        SiteChange::Domains(vec!["b.test".into(), "*.b.test".into()]),
    );
    assert_eq!(text.matches("server_name b.test *.b.test;").count(), 2);
    // certbot 按旧域名判断的跳转改为对全部域名生效
    assert!(!text.contains("$host = a.test"));
    assert!(text.contains("return 301 https://$host$request_uri;"));
    assert!(text.contains("proxy_set_header Host $host; # 手写"));
    assert_eq!(detail(&text).summary.readonly, None);

    let text = change(
        STATIC,
        SiteChange::Directory {
            root: "/srv/new".into(),
            index: "index.php index.html".into(),
        },
    );
    let d = detail(&text);
    assert_eq!(d.summary.root.as_deref(), Some("/srv/new"));
    assert_eq!(d.index, "index.php index.html");
    assert!(text.contains("location / {"));
}

#[test]
fn rejects_injection() {
    let bad = [
        SiteChange::Domains(vec!["a;}".into()]),
        SiteChange::Domains(vec![]),
        SiteChange::Directory {
            root: "/a; autoindex on".into(),
            index: String::new(),
        },
        SiteChange::Directory {
            root: "/a/../etc".into(),
            index: String::new(),
        },
        SiteChange::Proxy(Some("http://a/;}".into())),
        SiteChange::Php(Some("127.0.0.1:9000;".into())),
        SiteChange::Rewrite("$uri; return 200".into()),
        SiteChange::Redirects(vec![Redirect {
            path: "/a {".into(),
            target: "/b".into(),
            code: 301,
        }]),
        SiteChange::Access(AccessRule {
            mode: AccessMode::Deny,
            addresses: vec!["all".into()],
        }),
        SiteChange::Hotlink(Some(Hotlink {
            extensions: vec!["a)|(".into()],
            allowed: vec![],
            allow_empty: true,
        })),
    ];
    for c in bad {
        assert!(apply(STATIC, &c).is_err(), "{c:?}");
    }
}

#[test]
fn ssl_on_plain_site() {
    let on = change(STATIC, ssl_on(true));
    let d = detail(&on);
    assert!(d.force_https);
    assert_eq!(d.summary.ports, ["80", "443"]);
    assert_eq!(d.summary.ssl.unwrap().cert_path, "/etc/ssl/x/fullchain.pem");
    assert!(on.contains("if ($scheme = http)"));
    let relaxed = change(&on, ssl_on(false));
    assert!(!detail(&relaxed).force_https);
    let off = change(&on, SiteChange::Ssl(None));
    let d = detail(&off);
    assert!(d.summary.ssl.is_none() && !d.force_https);
    assert_eq!(d.summary.ports, ["80"]);
    assert!(!off.contains("ssl"));
}

#[test]
fn ssl_on_certbot_site() {
    assert!(detail(CERTBOT).force_https);
    // 保持强制跳转时只更换证书
    let swapped = change(CERTBOT, ssl_on(true));
    assert!(swapped.contains("ssl_certificate /etc/ssl/x/fullchain.pem;"));
    assert!(swapped.contains("$host = a.test") && !swapped.contains("ssl_protocols"));

    let relaxed = change(CERTBOT, ssl_on(false));
    let d = detail(&relaxed);
    assert!(!d.force_https);
    assert_eq!(d.summary.ports, ["443", "80"]);
    assert!(!relaxed.contains("return 301"));

    let off = change(CERTBOT, SiteChange::Ssl(None));
    assert!(!off.contains("ssl") && !off.contains("return 301"), "{off}");
    assert!(off.contains("listen 80;") && off.contains("proxy_pass"));
}

#[test]
fn proxy_replaces_and_restores_static_location() {
    let on = change(
        STATIC,
        SiteChange::Proxy(Some("http://127.0.0.1:8080".into())),
    );
    // 原规则只保存在区块参数里，不再生效
    assert!(on.lines().all(|l| !l.trim_start().starts_with("try_files")));
    assert_eq!(
        detail(&on).summary.proxy.as_deref(),
        Some("http://127.0.0.1:8080")
    );
    let changed = change(&on, SiteChange::Proxy(Some("http://127.0.0.1:9090".into())));
    assert!(changed.contains("9090") && !changed.contains("8080"));
    let locations = changed
        .lines()
        .filter(|l| l.trim_start().starts_with("location /"));
    assert_eq!(locations.count(), 1);
    let off = change(&changed, SiteChange::Proxy(None));
    assert!(off.contains("try_files $uri $uri/ =404;") && !off.contains("proxy_"));
    assert!(detail(&off).summary.proxy.is_none());

    // 手写代理只替换目标，不允许一键移除
    let edited = change(
        CERTBOT,
        SiteChange::Proxy(Some("http://127.0.0.1:4000".into())),
    );
    assert!(edited.contains("proxy_pass http://127.0.0.1:4000;"));
    assert!(edited.contains("# 手写"));
    assert!(apply(CERTBOT, &SiteChange::Proxy(None)).is_err());
    let custom = STATIC.replace("try_files $uri $uri/ =404;", "return 200;");
    assert!(apply(&custom, &SiteChange::Proxy(Some("http://a".into()))).is_err());
}

#[test]
fn php_adds_location_and_index() {
    let sock = "unix:/run/php/php8.3-fpm.sock";
    let on = change(STATIC, SiteChange::Php(Some(sock.into())));
    let d = detail(&on);
    assert_eq!(d.summary.php.as_deref(), Some(sock));
    assert!(d.index.starts_with("index.php "));
    let off = change(&on, SiteChange::Php(None));
    assert!(detail(&off).summary.php.is_none());
    let manual = "server {\n    server_name a;\n    location ~ \\.php$ {\n        include x;\n        fastcgi_pass 127.0.0.1:9000;\n    }\n}\n";
    let edited = change(manual, SiteChange::Php(Some(sock.into())));
    assert!(edited.contains(sock) && edited.contains("include x;"));
    assert!(apply(manual, &SiteChange::Php(None)).is_err());
}

#[test]
fn managed_settings_round_trip() {
    let redirects = vec![Redirect {
        path: "/old".into(),
        target: "https://b.test/new".into(),
        code: 302,
    }];
    let access = AccessRule {
        mode: AccessMode::Allow,
        addresses: vec!["10.0.0.0/8".into(), "1.2.3.4".into()],
    };
    let limit = RateLimit {
        rate_kb: 512,
        after_kb: 1024,
    };
    let hot = Hotlink {
        extensions: vec!["jpg".into(), "png".into()],
        allowed: vec!["cdn.test".into()],
        allow_empty: true,
    };
    let mut text = change(STATIC, SiteChange::Redirects(redirects.clone()));
    text = change(&text, SiteChange::Access(access.clone()));
    text = change(&text, SiteChange::RateLimit(Some(limit.clone())));
    text = change(&text, SiteChange::Hotlink(Some(hot.clone())));
    let d = detail(&text);
    assert_eq!(d.redirects, redirects);
    assert_eq!(d.access, access);
    assert_eq!(d.rate_limit, Some(limit));
    assert_eq!(d.hotlink, Some(hot));
    assert!(text.contains("allow 1.2.3.4;\n    deny all;"));
    assert!(text.contains("valid_referers none blocked server_names cdn.test;"));
    text = change(&text, SiteChange::Redirects(vec![]));
    text = change(&text, SiteChange::Access(AccessRule::default()));
    text = change(&text, SiteChange::RateLimit(None));
    text = change(&text, SiteChange::Hotlink(None));
    assert_eq!(text, STATIC);
}

#[test]
fn rewrite_rule() {
    let rule = "$uri $uri/ /index.php?$query_string";
    let text = change(STATIC, SiteChange::Rewrite(rule.into()));
    assert_eq!(detail(&text).try_files.as_deref(), Some(rule));
    let bare = "server {\n    server_name a;\n}\n";
    let text = change(bare, SiteChange::Rewrite(rule.into()));
    assert!(summarize(Path::new("a"), None, &text).is_some());
    assert_eq!(detail(&text).try_files.as_deref(), Some(rule));
    assert!(apply(CERTBOT, &SiteChange::Rewrite(rule.into())).is_err());
}
