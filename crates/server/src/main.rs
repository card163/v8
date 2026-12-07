use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use opsd::config::{Config, DEFAULT_CONFIG};
use opsd::{auth, modules, net, tls, util};
use std::io::{IsTerminal, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "opsd", version, about = "Linux 运维管理服务端")]
struct Cli {
    /// 配置文件路径
    #[arg(long, global = true, env = "OPSD_CONFIG", default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 生成配置文件与 TLS 证书（已存在的不会覆盖）
    Init {
        /// 监听地址，例如 0.0.0.0:7810（仅在首次生成配置时生效）
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// 写入证书的域名或 IP，可重复
        #[arg(long = "name")]
        names: Vec<String>,
        /// 重新生成 TLS 证书（客户端需要重新确认指纹）
        #[arg(long)]
        new_cert: bool,
    },
    /// 启动服务
    Serve,
    /// 管理登录账号
    #[command(subcommand)]
    User(UserCommand),
    /// 显示 TLS 证书指纹
    Fingerprint,
    /// 由 systemd 服务调用：解密存储密钥并挂载对象存储
    #[command(hide = true)]
    StorageRun {
        #[arg(long)]
        data_dir: PathBuf,
        id: String,
    },
    /// 由任务调度器调用：备份数据库
    #[command(hide = true)]
    BackupDb {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        job: String,
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// 不指定时备份全部用户数据库
        #[arg(long)]
        database: Option<String>,
        #[arg(long)]
        defaults_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum UserCommand {
    /// 新建账号
    Add {
        name: String,
        /// 从标准输入读取密码
        #[arg(long)]
        password_stdin: bool,
    },
    /// 重置密码
    Passwd {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// 删除账号
    Del { name: String },
    /// 列出账号
    List,
}

fn read_password(from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut s = String::new();
        std::io::stdin().take(1024).read_to_string(&mut s)?;
        return Ok(s.trim_end_matches(['\r', '\n']).to_string());
    }
    if !std::io::stdin().is_terminal() {
        bail!("当前不是交互终端，请使用 --password-stdin");
    }
    let first = rpassword::prompt_password(format!(
        "请输入密码（至少 {} 位）: ",
        auth::MIN_PASSWORD_LEN
    ))?;
    auth::check_password(&first)?;
    if rpassword::prompt_password("请再次输入: ")? != first {
        bail!("两次输入的密码不一致");
    }
    Ok(first)
}

fn init(
    path: &Path,
    listen: Option<SocketAddr>,
    mut names: Vec<String>,
    new_cert: bool,
) -> Result<()> {
    let cfg = if path.exists() {
        Config::load(path)?
    } else {
        let mut cfg = Config::default();
        if let Some(l) = listen {
            cfg.listen = l;
        }
        util::ensure_dir(path.parent().context("配置路径无效")?, 0o700)?;
        util::write_atomic(path, toml::to_string(&cfg)?.as_bytes(), 0o600)?;
        println!("已生成配置文件 {}", path.display());
        cfg
    };
    if new_cert || !cfg.tls_cert.exists() || !cfg.tls_key.exists() {
        if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            names.push(h.trim().to_string());
        }
        names.push("localhost".into());
        names.retain(|n| !n.is_empty() && n.is_ascii());
        names.dedup();
        tls::generate(&cfg.tls_cert, &cfg.tls_key, names)?;
        println!("已生成 TLS 证书 {}", cfg.tls_cert.display());
    }
    modules::Context::new(cfg.paths.clone()).prepare()?;
    println!("证书指纹 SHA-256: {}", tls::fingerprint(&cfg.tls_cert)?);
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init {
            listen,
            names,
            new_cert,
        } => init(&cli.config, listen, names, new_cert),
        Command::Serve => {
            tracing_subscriber::fmt()
                .with_target(false)
                .with_ansi(std::io::stdout().is_terminal())
                .init();
            // SAFETY: geteuid 无副作用
            if unsafe { libc::geteuid() } != 0 {
                tracing::warn!("opsd 未以 root 运行，多数管理操作将会失败");
            }
            let cfg = Config::load(&cli.config)?;
            if auth::UserStore::new(&cfg.users_file).load()?.is_empty() {
                tracing::warn!("尚未创建任何账号，请执行: opsd user add <用户名>");
            }
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let mut term =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                    tokio::select! {
                        r = net::serve(cfg) => r,
                        _ = term.recv() => Ok(()),
                        _ = tokio::signal::ctrl_c() => Ok(()),
                    }
                })
        }
        Command::User(cmd) => {
            let cfg = Config::load(&cli.config)?;
            let store = auth::UserStore::new(&cfg.users_file);
            match cmd {
                UserCommand::Add {
                    name,
                    password_stdin,
                } => {
                    if store.load()?.contains_key(&name) {
                        bail!("用户 {name} 已存在");
                    }
                    store.set_password(&name, &read_password(password_stdin)?, true)?;
                    println!("已创建账号 {name}");
                }
                UserCommand::Passwd {
                    name,
                    password_stdin,
                } => {
                    store.set_password(&name, &read_password(password_stdin)?, false)?;
                    println!("已更新 {name} 的密码");
                }
                UserCommand::Del { name } => {
                    store.delete(&name)?;
                    println!("已删除账号 {name}");
                }
                UserCommand::List => {
                    for name in store.load()?.keys() {
                        println!("{name}");
                    }
                }
            }
            Ok(())
        }
        Command::BackupDb {
            dir,
            job,
            keep,
            database,
            defaults_file,
        } => {
            let ctx = modules::Context::new(opsd::config::Paths {
                // 不读取设置文件，直接使用调度器给出的目录
                data_dir: PathBuf::from("/nonexistent"),
                backup_dir: dir,
                mysql_defaults_file: defaults_file,
                ..Default::default()
            });
            let database = database.unwrap_or_default();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(modules::mysql::run_backup_job(&ctx, &database, &job, keep))
        }
        Command::StorageRun { data_dir, id } => modules::storage::run_mount(&data_dir, &id),
        Command::Fingerprint => {
            let cfg = Config::load(&cli.config)?;
            println!("{}", tls::fingerprint(&cfg.tls_cert)?);
            Ok(())
        }
    }
}
