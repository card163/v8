use super::*;
use crate::config::Paths;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::os::unix::fs::symlink;

struct Env {
    ctx: Context,
    root: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Env {
    fn new() -> Env {
        let root =
            std::env::temp_dir().join(format!("opsd-files-{}", util::random_hex(6).unwrap()));
        fs::create_dir_all(root.join("secret")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("www/site")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let ctx = Context::new(Paths {
            data_dir: root.join("data"),
            ..Paths::default()
        });
        ctx.protect(vec![root.join("secret")]);
        fs::write(root.join("secret/key"), "KEY").unwrap();
        fs::write(root.join("www/site/index.html"), "hello").unwrap();
        Env { ctx, root }
    }

    fn p(&self, rel: &str) -> String {
        self.root.join(rel).to_string_lossy().into_owned()
    }

    async fn op(&self, op: FileOp) -> Result<String> {
        operate(&self.ctx, op).await
    }

    fn names(&self, rel: &str) -> Vec<String> {
        list(&self.ctx, &self.p(rel))
            .unwrap()
            .entries
            .into_iter()
            .map(|e| e.name)
            .collect()
    }
}

#[tokio::test]
async fn private_and_system_paths_are_protected() {
    let e = Env::new();
    let c = &e.ctx;
    for path in [
        e.p("secret/key"),
        e.p("data"),
        "relative".into(),
        e.p("www/../secret/key"),
    ] {
        assert!(read(c, &path).is_err(), "{path}");
        assert!(download(c, &path, 0).is_err(), "{path}");
    }
    assert!(list(c, &e.p("secret")).is_err());
    // 经由链接也不能进入
    symlink(e.root.join("secret"), e.root.join("www/leak")).unwrap();
    assert!(read(c, &e.p("www/leak/key")).is_err());
    assert!(list(c, &e.p("www/leak")).is_err());
    // 包含私密目录的上级不能复制、删除、打包
    let parent = e.root.to_string_lossy().into_owned();
    let copy = FileOp::Transfer {
        paths: vec![parent.clone()],
        target: e.p("www"),
        remove_source: false,
    };
    assert!(e.op(copy).await.is_err());
    let delete = FileOp::Delete {
        paths: vec![parent],
        permanent: true,
    };
    assert!(e.op(delete).await.is_err());
    for path in ["/", "/etc", "/usr/bin", "/etc/passwd", "/proc/1"] {
        let op = FileOp::Delete {
            paths: vec![path.into()],
            permanent: true,
        };
        assert!(e.op(op).await.is_err(), "{path}");
    }
    let found = search(c, &e.p(""), "key").unwrap();
    assert!(found.entries.is_empty(), "{:?}", found.entries);
}

#[tokio::test]
async fn create_edit_rename_copy_move() {
    let e = Env::new();
    e.op(FileOp::Create {
        path: e.p("www/new"),
        dir: true,
    })
    .await
    .unwrap();
    e.op(FileOp::Create {
        path: e.p("www/new/a.txt"),
        dir: false,
    })
    .await
    .unwrap();
    let file = read(&e.ctx, &e.p("www/new/a.txt")).unwrap();
    let save = |revision: &str| FileOp::Save {
        path: file.path.clone(),
        content: "改过".into(),
        revision: revision.into(),
    };
    fs::set_permissions(&file.path, fs::Permissions::from_mode(0o600)).unwrap();
    e.op(save(&file.revision)).await.unwrap();
    assert!(
        e.op(save(&file.revision)).await.is_err(),
        "过期版本应被拒绝"
    );
    assert_eq!(fs::read_to_string(&file.path).unwrap(), "改过");
    assert_eq!(fs::metadata(&file.path).unwrap().mode() & 0o777, 0o600);

    e.op(FileOp::Rename {
        path: file.path.clone(),
        name: "b.txt".into(),
    })
    .await
    .unwrap();
    assert!(e
        .op(FileOp::Rename {
            path: e.p("www/new/b.txt"),
            name: "../x".into(),
        })
        .await
        .is_err());
    symlink("/etc/hosts", e.root.join("www/new/link")).unwrap();
    let copy = FileOp::Transfer {
        paths: vec![e.p("www/new")],
        target: e.p("www/site"),
        remove_source: false,
    };
    e.op(copy.clone()).await.unwrap();
    e.op(copy).await.unwrap();
    assert!(e.names("www/site").contains(&"new.副本1".to_string()));
    // 链接按链接复制
    assert!(fs::read_link(e.root.join("www/site/new/link")).is_ok());
    let into_self = FileOp::Transfer {
        paths: vec![e.p("www/site")],
        target: e.p("www/site/new"),
        remove_source: true,
    };
    assert!(e.op(into_self).await.is_err());
    e.op(FileOp::Transfer {
        paths: vec![e.p("www/new/b.txt")],
        target: e.p("www"),
        remove_source: true,
    })
    .await
    .unwrap();
    assert!(e.names("www").contains(&"b.txt".to_string()));
    let listing = list(&e.ctx, &e.p("www")).unwrap();
    assert_eq!(listing.entries[0].kind, FileKind::Dir);
    assert!(listing.disk_total > 0);
    assert_eq!(
        search(&e.ctx, &e.p("www"), "INDEX").unwrap().entries.len(),
        1
    );
}

#[tokio::test]
async fn trash_restores_and_purges() {
    let e = Env::new();
    let path = e.p("www/site/index.html");
    let delete = FileOp::Delete {
        paths: vec![path.clone()],
        permanent: false,
    };
    e.op(delete.clone()).await.unwrap();
    assert!(!Path::new(&path).exists());
    let items = trash_list(&e.ctx).unwrap();
    assert_eq!((items.len(), items[0].path.as_str()), (1, path.as_str()));
    fs::write(&path, "other").unwrap();
    let restore = FileOp::Restore {
        id: items[0].id.clone(),
    };
    assert!(e.op(restore.clone()).await.is_err(), "不覆盖现有文件");
    fs::remove_file(&path).unwrap();
    e.op(restore).await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    e.op(delete).await.unwrap();
    e.op(FileOp::Purge { id: None }).await.unwrap();
    assert!(trash_list(&e.ctx).unwrap().is_empty());
    assert!(e.op(FileOp::Restore { id: "../x".into() }).await.is_err());
}

#[tokio::test]
async fn chunked_transfer() {
    let e = Env::new();
    let path = e.p("www/up.bin");
    let send = |offset: u64, data: &[u8], done: bool, overwrite: bool| {
        upload(
            &e.ctx,
            &path,
            "abc1",
            offset,
            &STANDARD.encode(data),
            done,
            overwrite,
        )
    };
    send(0, b"hello ", false, false).unwrap();
    assert!(!Path::new(&path).exists(), "完成前不出现目标文件");
    assert!(send(3, b"x", true, false).is_err(), "偏移错误");
    send(6, b"world", true, false).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"hello world");
    assert!(send(0, b"again", true, false).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    send(0, b"again", true, true).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    let chunk = download(&e.ctx, &path, 2).unwrap();
    assert_eq!(STANDARD.decode(chunk.data).unwrap(), b"ain");
    assert_eq!(chunk.size, 5);
    assert!(download(&e.ctx, &e.p("www"), 0).is_err());
    assert_eq!(fs::read_dir(e.root.join("www")).unwrap().count(), 2);
}

#[tokio::test]
async fn archive_round_trip_and_permissions() {
    let e = Env::new();
    // 以 - 开头的名称不会被当作命令选项
    fs::write(e.root.join("www/-rf"), "dash").unwrap();
    let archive = e.p("pack.tar.gz");
    e.op(FileOp::Compress {
        paths: vec![e.p("www/site"), e.p("www/-rf")],
        archive: archive.clone(),
        format: ArchiveFormat::TarGz,
    })
    .await
    .unwrap();
    e.op(FileOp::Extract {
        archive: archive.clone(),
        target: e.p("out"),
    })
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(e.root.join("out/-rf")).unwrap(), "dash");
    assert!(e.root.join("out/site/index.html").exists());
    assert!(e
        .op(FileOp::Extract {
            archive,
            target: "/etc".into(),
        })
        .await
        .is_err());

    // SAFETY: geteuid / getegid 无副作用
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let owner = account_name(uid, false);
    let group = account_name(gid, true);
    let chmod = |mode: &str| FileOp::Permissions {
        paths: vec![e.p("out")],
        mode: mode.into(),
        owner: owner.clone(),
        group: group.clone(),
        recursive: true,
    };
    assert!(e.op(chmod("999")).await.is_err());
    if e.op(chmod("750")).await.is_ok() {
        let meta = fs::metadata(e.root.join("out/-rf")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o750);
    }
}
