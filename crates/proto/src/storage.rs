//! 对象存储：把阿里云 OSS、腾讯云 COS、华为云 OBS 的存储桶挂载成服务器上的目录。

use serde::{Deserialize, Serialize};

/// 服务端支持对象存储挂载时在登录回复中声明
pub const FEATURE_STORAGE: &str = "storage";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageProvider {
    /// 阿里云对象存储 OSS
    AliyunOss,
    /// 腾讯云对象存储 COS
    TencentCos,
    /// 华为云对象存储 OBS
    HuaweiObs,
}

impl StorageProvider {
    pub const ALL: [StorageProvider; 3] = [
        StorageProvider::AliyunOss,
        StorageProvider::TencentCos,
        StorageProvider::HuaweiObs,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StorageProvider::AliyunOss => "阿里云 OSS",
            StorageProvider::TencentCos => "腾讯云 COS",
            StorageProvider::HuaweiObs => "华为云 OBS",
        }
    }

    pub fn default_region(self) -> &'static str {
        match self {
            StorageProvider::AliyunOss => "cn-hangzhou",
            StorageProvider::TencentCos => "ap-guangzhou",
            StorageProvider::HuaweiObs => "cn-north-4",
        }
    }

    /// 由区域推出的默认接入点（Endpoint），不含协议
    pub fn endpoint(self, region: &str) -> String {
        match self {
            StorageProvider::AliyunOss => format!("oss-{region}.aliyuncs.com"),
            StorageProvider::TencentCos => format!("cos.{region}.myqcloud.com"),
            StorageProvider::HuaweiObs => format!("obs.{region}.myhuaweicloud.com"),
        }
    }

    /// 凭证字段在各云控制台里的叫法
    pub fn key_labels(self) -> (&'static str, &'static str) {
        match self {
            StorageProvider::AliyunOss => ("AccessKey ID", "AccessKey Secret"),
            StorageProvider::TencentCos => ("SecretId", "SecretKey"),
            StorageProvider::HuaweiObs => ("Access Key（AK）", "Secret Key（SK）"),
        }
    }
}

/// 新建或修改一个存储配置
#[derive(Clone, Serialize, Deserialize)]
pub struct StorageSpec {
    /// 新建时为空，由服务端生成
    pub id: String,
    pub name: String,
    pub provider: StorageProvider,
    pub region: String,
    /// 留空使用由区域推出的默认接入点
    pub endpoint: String,
    pub bucket: String,
    /// 只挂载桶内的这个子目录，留空为整个桶
    pub prefix: String,
    /// 挂载到服务器上的目录
    pub mount_path: String,
    pub access_key: String,
    /// 修改时留空表示不改
    pub secret_key: String,
}

// 密钥不能出现在日志里
impl std::fmt::Debug for StorageSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageSpec")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageRemote {
    pub id: String,
    pub name: String,
    pub provider: StorageProvider,
    pub region: String,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub mount_path: String,
    /// 只显示末尾几位
    pub access_key_hint: String,
    /// 当前是否已挂载
    pub mounted: bool,
    /// 当前是否被设为数据库备份目录
    pub is_backup_dir: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageStatus {
    /// 已安装的 rclone 版本，空表示未安装
    pub rclone: String,
    /// 是否有 FUSE 支持
    pub fuse: bool,
    pub remotes: Vec<StorageRemote>,
    pub backup_dir: String,
}
