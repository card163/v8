//! 服务器文件管理。路径一律为服务器上的绝对路径。

use serde::{Deserialize, Serialize};

/// 服务端支持文件管理时在登录回复中声明
pub const FEATURE_FILES: &str = "files";
/// 上传与下载每块的字节数（传输时经 Base64 编码）
pub const FILE_CHUNK: usize = 512 * 1024;
/// 在线编辑的文件大小上限
pub const MAX_EDIT_SIZE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileKind {
    File,
    Dir,
    /// 套接字、设备等
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// 列目录时为文件名，搜索结果中为完整路径
    pub name: String,
    /// 符号链接时是目标的类型
    pub kind: FileKind,
    /// 符号链接指向的路径
    pub link: Option<String>,
    pub size: u64,
    /// 权限位，如 0o644
    pub mode: u32,
    pub owner: String,
    pub group: String,
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileListing {
    /// 解析后的目录路径
    pub path: String,
    pub entries: Vec<FileEntry>,
    /// 条目过多，只返回了一部分
    pub truncated: bool,
    /// 所在文件系统的可用与总字节数
    pub disk_free: u64,
    pub disk_total: u64,
    pub utc_offset: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextFile {
    pub path: String,
    pub content: String,
    /// 保存时用于发现他人修改
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChunk {
    /// Base64
    pub data: String,
    pub offset: u64,
    /// 文件总大小
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashItem {
    pub id: String,
    /// 删除前的完整路径
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub deleted_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveFormat {
    TarGz,
    Zip,
}

impl ArchiveFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::TarGz => "tar.gz",
            ArchiveFormat::Zip => "zip",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FileOp {
    /// 新建空文件或目录
    Create {
        path: String,
        dir: bool,
    },
    Rename {
        path: String,
        name: String,
    },
    /// 复制或移动到目标目录
    Transfer {
        paths: Vec<String>,
        target: String,
        remove_source: bool,
    },
    /// `permanent` 为假时移入回收站
    Delete {
        paths: Vec<String>,
        permanent: bool,
    },
    Permissions {
        paths: Vec<String>,
        /// 八进制，如 "755"
        mode: String,
        owner: String,
        group: String,
        recursive: bool,
    },
    /// 把同一目录中的若干项打包
    Compress {
        paths: Vec<String>,
        archive: String,
        format: ArchiveFormat,
    },
    Extract {
        archive: String,
        target: String,
    },
    Save {
        path: String,
        content: String,
        revision: String,
    },
    Restore {
        id: String,
    },
    /// 彻底删除回收站中的一项；`None` 清空回收站
    Purge {
        id: Option<String>,
    },
    /// 放弃未完成的上传
    AbortUpload {
        path: String,
        id: String,
    },
}

impl FileOp {
    pub fn label(&self) -> &'static str {
        match self {
            FileOp::Create { dir: true, .. } => "新建目录",
            FileOp::Create { .. } => "新建文件",
            FileOp::Rename { .. } => "重命名",
            FileOp::Transfer {
                remove_source: true,
                ..
            } => "移动",
            FileOp::Transfer { .. } => "复制",
            FileOp::Delete { .. } => "删除",
            FileOp::Permissions { .. } => "修改权限",
            FileOp::Compress { .. } => "压缩",
            FileOp::Extract { .. } => "解压",
            FileOp::Save { .. } => "保存文件",
            FileOp::Restore { .. } => "恢复",
            FileOp::Purge { .. } => "清除回收站",
            FileOp::AbortUpload { .. } => "取消上传",
        }
    }
}
