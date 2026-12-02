//! 通过 docker CLI 管理容器与镜像。

use super::Context;
use crate::exec::{self, DEFAULT_TIMEOUT, LONG_TIMEOUT};
use crate::util;
use anyhow::{bail, Result};
use ops_proto::{ContainerAction, RunContainer, Table};

/// 将 `--format '{{json .}}'` 的逐行输出转换为表格
fn parse_table(output: &str, columns: &[(&str, &str)]) -> Table {
    let rows = output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|v| {
            columns
                .iter()
                .map(|(key, _)| v[*key].as_str().unwrap_or("").to_string())
                .collect()
        })
        .collect();
    Table {
        columns: columns.iter().map(|(_, title)| title.to_string()).collect(),
        rows,
    }
}

async fn list(args: &[&str], columns: &[(&str, &str)]) -> Result<Table> {
    let mut full = args.to_vec();
    full.extend(["--format", "{{json .}}"]);
    let out = exec::check("docker", &full, DEFAULT_TIMEOUT).await?;
    Ok(parse_table(&out.stdout, columns))
}

pub async fn containers() -> Result<Table> {
    list(
        &["ps", "-a"],
        &[
            ("ID", "ID"),
            ("Names", "名称"),
            ("Image", "镜像"),
            ("State", "状态"),
            ("Status", "详情"),
            ("Ports", "端口"),
        ],
    )
    .await
}

pub async fn images() -> Result<Table> {
    list(
        &["images"],
        &[
            ("ID", "ID"),
            ("Repository", "仓库"),
            ("Tag", "标签"),
            ("Size", "大小"),
            ("CreatedSince", "创建时间"),
        ],
    )
    .await
}

pub async fn stats() -> Result<Table> {
    list(
        &["stats", "--no-stream"],
        &[
            ("Name", "容器"),
            ("CPUPerc", "CPU"),
            ("MemUsage", "内存"),
            ("MemPerc", "内存%"),
            ("NetIO", "网络 I/O"),
            ("BlockIO", "磁盘 I/O"),
        ],
    )
    .await
}

pub async fn volumes() -> Result<Table> {
    list(&["volume", "ls"], &[("Name", "名称"), ("Driver", "驱动")]).await
}

pub async fn networks() -> Result<Table> {
    list(
        &["network", "ls"],
        &[
            ("ID", "ID"),
            ("Name", "名称"),
            ("Driver", "驱动"),
            ("Scope", "范围"),
        ],
    )
    .await
}

fn object_id(id: &str) -> Result<&str> {
    util::check_name("容器/镜像标识", id, "_.-", 128)?;
    Ok(id)
}

/// 镜像引用，如 `registry:5000/ns/name:tag@sha256:...`
fn image_ref(s: &str) -> Result<&str> {
    util::check_name("镜像名", s, "_.-/:@", 255)?;
    Ok(s)
}

pub async fn action(id: &str, action: ContainerAction) -> Result<String> {
    let verb = match action {
        ContainerAction::Start => "start",
        ContainerAction::Stop => "stop",
        ContainerAction::Restart => "restart",
        ContainerAction::Remove => "rm",
    };
    exec::check("docker", &[verb, object_id(id)?], DEFAULT_TIMEOUT * 2).await?;
    Ok(format!("docker {verb} {id} 完成"))
}

pub async fn logs(id: &str, lines: u32) -> Result<String> {
    let n = lines.clamp(1, 5000).to_string();
    let args = ["logs", "--tail", n.as_str(), "--timestamps", object_id(id)?];
    Ok(exec::check("docker", &args, DEFAULT_TIMEOUT)
        .await?
        .combined())
}

pub async fn inspect(id: &str) -> Result<String> {
    Ok(
        exec::check("docker", &["inspect", object_id(id)?], DEFAULT_TIMEOUT)
            .await?
            .stdout,
    )
}

pub async fn pull(image: &str) -> Result<String> {
    let out = exec::check("docker", &["pull", image_ref(image)?], LONG_TIMEOUT).await?;
    Ok(util::last_lines(&out.combined(), 10))
}

pub async fn remove_image(id: &str) -> Result<String> {
    let out = exec::check("docker", &["rmi", image_ref(id)?], DEFAULT_TIMEOUT).await?;
    Ok(util::last_lines(&out.combined(), 10))
}

fn check_port(p: &str) -> Result<()> {
    let spec = p
        .strip_suffix("/tcp")
        .or_else(|| p.strip_suffix("/udp"))
        .or_else(|| p.strip_suffix("/sctp"))
        .unwrap_or(p);
    let ok = spec.starts_with(|c: char| c.is_ascii_digit() || c == '[')
        && spec
            .chars()
            .all(|c| c.is_ascii_hexdigit() || ".:[]-".contains(c));
    if !ok {
        bail!("端口映射无效: {p:?}");
    }
    Ok(())
}

fn check_env(e: &str) -> Result<()> {
    let Some((key, value)) = e.split_once('=') else {
        bail!("环境变量需为 KEY=VALUE 格式");
    };
    let key_ok = !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !key_ok || value.contains(['\0', '\n']) {
        bail!("环境变量无效: {key:?}");
    }
    Ok(())
}

fn check_volume(v: &str) -> Result<()> {
    let parts: Vec<&str> = v.split(':').collect();
    let ok = matches!(parts.len(), 2 | 3)
        && !parts[0].is_empty()
        && !parts[0].starts_with('-')
        // 来源为绝对路径或命名卷
        && (parts[0].starts_with('/') || util::check_name("卷名", parts[0], "_.-", 128).is_ok())
        && parts[1].starts_with('/')
        && parts
            .get(2)
            .is_none_or(|m| matches!(*m, "ro" | "rw" | "z" | "Z" | "ro,z" | "ro,Z"))
        && !v.contains(['\0', '\n']);
    if !ok {
        bail!("挂载配置无效: {v:?}");
    }
    Ok(())
}

/// 生成 `docker run` 参数（环境变量单独写入文件，避免出现在进程列表中）
fn run_args(spec: &RunContainer, env_file: Option<&str>) -> Result<Vec<String>> {
    let image = image_ref(&spec.image)?;
    let mut args: Vec<String> = vec!["run".into(), "--detach".into()];
    if !spec.name.is_empty() {
        util::check_name("容器名", &spec.name, "_.-", 128)?;
        args.extend(["--name".into(), spec.name.clone()]);
    }
    match spec.restart.as_str() {
        "" | "no" => {}
        r @ ("always" | "unless-stopped" | "on-failure") => {
            args.extend(["--restart".into(), r.into()])
        }
        r => bail!("重启策略无效: {r:?}"),
    }
    for p in &spec.ports {
        check_port(p)?;
        args.extend(["--publish".into(), p.clone()]);
    }
    for v in &spec.volumes {
        check_volume(v)?;
        args.extend(["--volume".into(), v.clone()]);
    }
    for e in &spec.env {
        check_env(e)?;
    }
    if let Some(f) = env_file {
        args.extend(["--env-file".into(), f.into()]);
    }
    args.push(image.into());
    Ok(args)
}

pub async fn run_container(ctx: &Context, spec: &RunContainer) -> Result<String> {
    let env_path = ctx
        .paths
        .data_dir
        .join(format!("env-{}", util::random_hex(8)?));
    let env_str = (!spec.env.is_empty()).then(|| env_path.to_string_lossy().into_owned());
    let args = run_args(spec, env_str.as_deref())?;
    if env_str.is_some() {
        let body = spec.env.join("\n") + "\n";
        util::write_atomic(&env_path, body.as_bytes(), 0o600)?;
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = exec::check("docker", &refs, LONG_TIMEOUT).await;
    if env_str.is_some() {
        let _ = std::fs::remove_file(&env_path);
    }
    Ok(format!(
        "容器已启动: {}",
        util::last_lines(&result?.stdout, 1)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_validation() {
        let mut spec = RunContainer {
            image: "nginx:1.27".into(),
            name: "web".into(),
            ports: vec!["127.0.0.1:8080:80/tcp".into()],
            env: vec!["A=b c".into()],
            volumes: vec!["/srv/www:/usr/share/nginx/html:ro".into()],
            restart: "unless-stopped".into(),
        };
        let args = run_args(&spec, Some("/tmp/e")).unwrap();
        assert_eq!(args.last().unwrap(), "nginx:1.27");
        assert!(!args.iter().any(|a| a.contains("A=b")));
        spec.image = "--privileged".into();
        assert!(run_args(&spec, None).is_err());
        assert!(check_port("--net=host").is_err());
        assert!(check_volume("-v:/x").is_err());
        assert!(check_volume("data:/x").is_ok());
        assert!(check_env("1A=2").is_err());
        assert!(object_id("-f").is_err());
    }

    /// 需要本机可用的 Docker：
    /// `cargo test -p opsd -- --ignored docker_lifecycle`
    #[tokio::test]
    #[ignore = "需要 Docker 守护进程"]
    async fn docker_lifecycle() {
        let tmp = std::env::temp_dir().join(format!("opsd-dk-{}", util::random_hex(6).unwrap()));
        std::fs::create_dir_all(&tmp).unwrap();
        let ctx = Context::new(crate::config::Paths {
            data_dir: tmp.clone(),
            ..Default::default()
        });
        let name = format!("opsd-smoke-{}", util::random_hex(4).unwrap());
        pull("nginx:alpine").await.unwrap();
        let spec = RunContainer {
            image: "nginx:alpine".into(),
            name: name.clone(),
            ports: vec!["127.0.0.1::80".into()],
            env: vec!["OPSD_SMOKE=a b".into()],
            volumes: vec![],
            restart: "no".into(),
        };
        run_container(&ctx, &spec).await.unwrap();
        // 先收集结果再断言，保证测试容器一定被删除
        let listed = containers().await;
        let inspected = inspect(&name).await;
        let logged = logs(&name, 20).await;
        let used = stats().await;
        let others = (images().await, volumes().await, networks().await);
        let stopped = action(&name, ContainerAction::Stop).await;
        let removed = action(&name, ContainerAction::Remove).await;

        let table = listed.unwrap();
        let row = table
            .rows
            .iter()
            .find(|r| r[1] == name)
            .expect("容器未列出");
        assert!(!row[0].is_empty() && !row[2].is_empty());
        assert_eq!(row[3], "running");
        assert!(inspected.unwrap().contains("OPSD_SMOKE=a b"));
        logged.unwrap();
        assert!(used
            .unwrap()
            .rows
            .iter()
            .any(|r| r[0] == name && !r[1].is_empty()));
        assert!(!others.0.unwrap().rows.is_empty());
        others.1.unwrap();
        assert!(others.2.unwrap().rows.iter().any(|r| r[1] == "bridge"));
        stopped.unwrap();
        removed.unwrap();
        assert!(
            std::fs::read_dir(&tmp).unwrap().next().is_none(),
            "环境变量文件未清理"
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn table_parsing() {
        let t = parse_table(
            "{\"Name\":\"a\",\"Driver\":\"local\"}\ngarbage\n",
            &[("Name", "名称"), ("Driver", "驱动")],
        );
        assert_eq!(t.rows, vec![vec!["a".to_string(), "local".to_string()]]);
    }
}
