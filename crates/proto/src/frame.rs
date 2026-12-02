//! 帧格式：4 字节大端长度 + JSON 载荷。

use serde::{de::DeserializeOwned, Serialize};
use std::io::{Error, ErrorKind, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 认证前客户端帧上限
pub const MAX_LOGIN_FRAME: usize = 4 * 1024;
/// 认证后客户端帧上限
pub const MAX_REQUEST_FRAME: usize = 2 * 1024 * 1024;
/// 服务端帧上限
pub const MAX_REPLY_FRAME: usize = 32 * 1024 * 1024;

/// 读取一帧。超过 `limit` 的长度声明会在分配内存之前被拒绝。
///
/// 非取消安全：超时或取消后必须丢弃该连接。
pub async fn read<T: DeserializeOwned>(
    r: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T> {
    let len = r.read_u32().await? as usize;
    if len > limit {
        return Err(Error::new(ErrorKind::InvalidData, "数据帧过大"));
    }
    // 随数据到达逐步扩容，避免仅凭长度声明就占用大量内存
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    r.take(len as u64).read_to_end(&mut buf).await?;
    if buf.len() != len {
        return Err(Error::new(ErrorKind::UnexpectedEof, "连接中断"));
    }
    serde_json::from_slice(&buf).map_err(|_| Error::new(ErrorKind::InvalidData, "数据格式错误"))
}

pub async fn write<T: Serialize>(
    w: &mut (impl AsyncWrite + Unpin),
    msg: &T,
    limit: usize,
) -> Result<()> {
    let mut buf = vec![0u8; 4];
    serde_json::to_writer(&mut buf, msg)?;
    let len = buf.len() - 4;
    if len > limit {
        return Err(Error::new(ErrorKind::InvalidInput, "数据帧过大"));
    }
    buf[..4].copy_from_slice(&(len as u32).to_be_bytes());
    w.write_all(&buf).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_and_limits() {
        let mut buf = Vec::new();
        write(&mut buf, &"hello", 100).await.unwrap();
        let back: String = read(&mut buf.as_slice(), 100).await.unwrap();
        assert_eq!(back, "hello");
        assert!(read::<String>(&mut buf.as_slice(), 3).await.is_err());
        assert!(read::<String>(&mut &buf[..buf.len() - 1], 100)
            .await
            .is_err());
        assert!(write(&mut Vec::new(), &"hello", 3).await.is_err());
    }
}
