//! 文件管理联调：在一次性容器里以 root 运行的 opsd 上操作文件。
//! 由 `scripts/files-test.sh` 调用，切勿对生产服务器运行。

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ops_client::net::{self, Client, Event};
use ops_proto::*;
use std::process::Command;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Run {
    client: Client,
    rx: UnboundedReceiver<Event>,
    container: String,
    failures: u32,
}

impl Run {
    async fn call(&mut self, request: Request) -> Result<Result<Response, String>> {
        self.client.call(request);
        match self.rx.recv().await.context("连接关闭")? {
            Event::Reply { result, .. } => Ok(result),
            Event::Closed(reason) => bail!("连接关闭: {reason}"),
        }
    }

    fn check(&mut self, name: &str, passed: bool, detail: &str) {
        let short: String = detail.replace('\n', " | ").chars().take(220).collect();
        println!("[{}] {name}: {short}", if passed { "PASS" } else { "FAIL" });
        self.failures += u32::from(!passed);
    }

    fn sh(&self, script: &str) -> Result<String> {
        let out = Command::new("docker")
            .args(["exec", &self.container, "sh", "-c", script])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    async fn op(&mut self, name: &str, op: FileOp, ok: bool) -> Result<()> {
        let result = self.call(Request::FileOperate(op)).await?;
        self.check(name, result.is_ok() == ok, &format!("{result:?}"));
        Ok(())
    }

    async fn list(&mut self, path: &str) -> Result<FileListing> {
        match self.call(Request::FileList { path: path.into() }).await? {
            Ok(Response::Listing(l)) => Ok(l),
            other => bail!("无法列目录: {other:?}"),
        }
    }

    async fn upload(&mut self, path: &str, data: &[u8], overwrite: bool) -> Result<bool> {
        let mut offset = 0;
        loop {
            let end = (offset + FILE_CHUNK).min(data.len());
            let request = Request::FileUpload {
                path: path.into(),
                id: "t1".into(),
                offset: offset as u64,
                data: STANDARD.encode(&data[offset..end]),
                done: end == data.len(),
                overwrite,
            };
            if self.call(request).await?.is_err() {
                return Ok(false);
            }
            if end == data.len() {
                return Ok(true);
            }
            offset = end;
        }
    }

    async fn download(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        loop {
            let request = Request::FileDownload {
                path: path.into(),
                offset: data.len() as u64,
            };
            let chunk = match self.call(request).await? {
                Ok(Response::Chunk(c)) => c,
                other => bail!("下载失败: {other:?}"),
            };
            data.extend(STANDARD.decode(chunk.data)?);
            if data.len() as u64 >= chunk.size {
                return Ok(data);
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let var = |k: &str| std::env::var(k).with_context(|| format!("缺少环境变量 {k}"));
    let (tx, rx) = unbounded_channel();
    let client = net::connect(
        &var("OPS_ADDR")?,
        &var("OPS_USER")?,
        &var("OPS_PASSWORD")?,
        &var("OPS_FINGERPRINT")?,
        move |e| {
            let _ = tx.send(e);
        },
    )
    .await?;
    let supported = client.supports(FEATURE_FILES);
    let mut r = Run {
        client,
        rx,
        container: var("OPS_CONTAINER")?,
        failures: 0,
    };
    r.check("服务端声明支持", supported, "");
    let root = r.list("/").await?;
    r.check(
        "根目录列表",
        root.entries
            .iter()
            .any(|e| e.name == "etc" && e.owner == "root")
            && root.disk_total > 0,
        &format!("{} 项", root.entries.len()),
    );

    // 凭据与系统路径保护
    for path in [
        "/etc/opsd/users.json",
        "/etc/opsd/tls/server.key",
        "/var/lib/opsd/jobs.db",
        "/var/log/opsd/audit.log",
    ] {
        let read = r.call(Request::FileRead { path: path.into() }).await?;
        let get = r
            .call(Request::FileDownload {
                path: path.into(),
                offset: 0,
            })
            .await?;
        r.check(
            &format!("拒绝读取 {path}"),
            read.is_err() && get.is_err(),
            &format!("{read:?}"),
        );
    }
    r.sh("ln -s /etc/opsd /tmp/sneak")?;
    let via = r
        .call(Request::FileRead {
            path: "/tmp/sneak/users.json".into(),
        })
        .await?;
    r.check("拒绝经链接读取", via.is_err(), &format!("{via:?}"));
    for path in [
        "/etc",
        "/usr/local/bin/opsd",
        "/etc/passwd",
        "/usr/local",
        "/proc/1",
    ] {
        let op = FileOp::Delete {
            paths: vec![path.into()],
            permanent: true,
        };
        r.op(&format!("拒绝删除 {path}"), op, false).await?;
    }
    let overwrite = r.upload("/usr/local/bin/opsd", b"bad", true).await?;
    r.check("拒绝覆盖 opsd 程序", !overwrite, "");

    // 日常操作
    let dir = "/srv/files-test";
    r.op(
        "新建目录",
        FileOp::Create {
            path: dir.into(),
            dir: true,
        },
        true,
    )
    .await?;
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let path = format!("{dir}/大 文件.bin");
    let sent = r.upload(&path, &big, false).await?;
    r.check("分块上传 3 MB", sent, "");
    let sum = r.sh(&format!("wc -c < '{path}'; stat -c %a '{path}'"))?;
    r.check("大小与权限", sum == "3000000\n644", &sum);
    let again = r.upload(&path, b"x", false).await?;
    r.check("不允许静默覆盖", !again, "");
    let back = r.download(&path).await?;
    r.check("下载内容一致", back == big, &format!("{} 字节", back.len()));
    let empty = r.upload(&format!("{dir}/empty"), b"", false).await?;
    r.check("上传空文件", empty, "");

    // 编辑时保留属主与权限
    r.sh(&format!(
        "printf 'v1\\n' > {dir}/conf.ini; chown nobody:nogroup {dir}/conf.ini 2>/dev/null || chown nobody:nobody {dir}/conf.ini; chmod 640 {dir}/conf.ini"
    ))?;
    let file = match r
        .call(Request::FileRead {
            path: format!("{dir}/conf.ini"),
        })
        .await?
    {
        Ok(Response::TextFile(f)) => f,
        other => bail!("读取失败: {other:?}"),
    };
    r.op(
        "保存文件",
        FileOp::Save {
            path: file.path.clone(),
            content: "v2 中文\n".into(),
            revision: file.revision,
        },
        true,
    )
    .await?;
    let meta = r.sh(&format!(
        "stat -c '%a %U' {dir}/conf.ini; cat {dir}/conf.ini"
    ))?;
    r.check("属主权限不变", meta == "640 nobody\nv2 中文", &meta);

    r.op(
        "修改权限与属主",
        FileOp::Permissions {
            paths: vec![dir.into()],
            mode: "750".into(),
            owner: "nobody".into(),
            group: "root".into(),
            recursive: true,
        },
        true,
    )
    .await?;
    let perms = r.sh(&format!("stat -c '%a %U %G' {dir} {dir}/empty"))?;
    r.check(
        "递归权限生效",
        perms == "750 nobody root\n750 nobody root",
        &perms,
    );
    // 目录中指向系统文件的链接不能让权限修改“穿透”
    r.sh(&format!("ln -s /etc/shadow {dir}/trap"))?;
    let before = r.sh("stat -c '%a %U' /etc/shadow")?;
    r.op(
        "含链接的递归权限",
        FileOp::Permissions {
            paths: vec![dir.into()],
            mode: "777".into(),
            owner: "nobody".into(),
            group: "root".into(),
            recursive: true,
        },
        true,
    )
    .await?;
    let after = r.sh("stat -c '%a %U' /etc/shadow")?;
    r.check("链接目标未被修改", before == after, &after);
    r.sh(&format!("rm {dir}/trap"))?;

    for (format, name) in [
        (ArchiveFormat::TarGz, "pack.tar.gz"),
        (ArchiveFormat::Zip, "pack.zip"),
    ] {
        let archive = format!("/srv/{name}");
        r.op(
            &format!("压缩 {name}"),
            FileOp::Compress {
                paths: vec![dir.into()],
                archive: archive.clone(),
                format,
            },
            true,
        )
        .await?;
        let target = format!("/srv/out-{name}");
        r.op(
            &format!("解压 {name}"),
            FileOp::Extract {
                archive,
                target: target.clone(),
            },
            true,
        )
        .await?;
        // 精简镜像可能没有 cmp
        let sums = r.sh(&format!(
            "sha256sum < '{target}/files-test/大 文件.bin'; sha256sum < '{path}'"
        ))?;
        let lines: Vec<&str> = sums.lines().collect();
        r.check(
            "解压内容一致",
            lines.len() == 2 && lines[0] == lines[1],
            &sums,
        );
    }

    let found = r
        .call(Request::FileSearch {
            path: "/srv".into(),
            query: "conf.ini".into(),
        })
        .await?;
    r.check(
        "搜索子目录",
        matches!(&found, Ok(Response::Listing(l)) if l.entries.len() >= 3),
        &format!("{found:?}"),
    );
    let size = r.call(Request::FileSize { path: dir.into() }).await?;
    r.check(
        "目录大小",
        matches!(&size, Ok(Response::Text(t)) if t.parse::<u64>().is_ok_and(|n| n >= 3_000_000)),
        &format!("{size:?}"),
    );

    // 回收站
    r.op(
        "移入回收站",
        FileOp::Delete {
            paths: vec![dir.into()],
            permanent: false,
        },
        true,
    )
    .await?;
    let Ok(Response::Trash(items)) = r.call(Request::TrashList).await? else {
        bail!("无法读取回收站");
    };
    r.check(
        "回收站记录",
        items.len() == 1 && items[0].path == dir && r.sh(&format!("ls {dir} 2>&1 | wc -l"))? != "3",
        &format!("{items:?}"),
    );
    r.op(
        "从回收站恢复",
        FileOp::Restore {
            id: items[0].id.clone(),
        },
        true,
    )
    .await?;
    let restored = r.sh(&format!("cat {dir}/conf.ini"))?;
    r.check("恢复内容", restored == "v2 中文", &restored);

    let audit = r.sh("cat /var/log/opsd/audit.log")?;
    r.check(
        "审计记录",
        audit.contains("file download")
            && audit.contains("file upload finished")
            && audit.contains("修改权限")
            && !audit.contains("v2 中文"),
        audit.lines().last().unwrap_or(""),
    );

    println!("失败项: {}", r.failures);
    std::process::exit(i32::from(r.failures > 0));
}
