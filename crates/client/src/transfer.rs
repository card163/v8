//! 上传与下载：按块顺序传输，一次进行一个任务。

use crate::app::{Session, Slot, Tag, ToastKind};
use base64::{engine::general_purpose::STANDARD, Engine};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{FileChunk, FileOp, Request, FILE_CHUNK};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Waiting,
    Active,
    Done,
    Failed(String),
    Cancelled,
}

impl State {
    pub fn finished(&self) -> bool {
        !matches!(self, State::Waiting | State::Active)
    }
}

pub struct Transfer {
    pub id: u64,
    pub upload: bool,
    pub local: PathBuf,
    pub remote: String,
    /// 已传输与总字节数
    pub done: u64,
    pub total: u64,
    pub state: State,
    overwrite: bool,
    /// 服务端区分各次上传的编号
    token: String,
    /// 已发出、尚未得到回复的数据块长度
    in_flight: u64,
    /// 下载时记录源文件修改时间，传输中变化则放弃
    modified: Option<i64>,
}

#[derive(Default)]
pub struct Transfers {
    pub list: Vec<Transfer>,
    next: u64,
}

impl Transfers {
    pub fn pending(&self) -> usize {
        self.list.iter().filter(|t| !t.state.finished()).count()
    }

    fn push(&mut self, upload: bool, local: PathBuf, remote: String, total: u64, overwrite: bool) {
        self.next += 1;
        // 编号只需在本机的并发上传之间不重复
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        self.list.push(Transfer {
            id: self.next,
            upload,
            local,
            remote,
            done: 0,
            total,
            state: State::Waiting,
            overwrite,
            token: format!("{seed:x}{}", self.next),
            in_flight: 0,
            modified: None,
        });
    }

    pub fn upload(&mut self, local: PathBuf, remote: String, size: u64, overwrite: bool) {
        self.push(true, local, remote, size, overwrite);
    }

    pub fn download(&mut self, remote: String, local: PathBuf, size: u64) {
        self.push(false, local, remote, size, false);
    }

    fn get(&mut self, id: u64) -> Option<&mut Transfer> {
        self.list.iter_mut().find(|t| t.id == id)
    }

    pub fn clear_finished(&mut self) {
        self.list.retain(|t| !t.state.finished());
    }
}

/// 下载中的临时文件
fn partial(local: &Path) -> PathBuf {
    let mut name = local.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    local.with_file_name(name)
}

fn read_block(path: &Path, offset: u64) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::with_capacity(FILE_CHUNK);
    file.take(FILE_CHUNK as u64).read_to_end(&mut data)?;
    Ok(data)
}

/// 写入收到的数据块，全部到齐后改名。返回是否完成。
fn store_block(t: &mut Transfer, chunk: &FileChunk) -> Result<bool, String> {
    if chunk.offset != t.done {
        return Err(tr("数据块顺序错误").into());
    }
    if t.modified.is_some_and(|m| m != chunk.modified) || (t.done > 0 && t.total != chunk.size) {
        return Err(tr("服务器上的文件在下载过程中发生了变化").into());
    }
    t.modified = Some(chunk.modified);
    t.total = chunk.size;
    let data = STANDARD
        .decode(&chunk.data)
        .map_err(|_| tr("数据编码错误").to_string())?;
    let part = partial(&t.local);
    let write = || -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true);
        if t.done == 0 {
            options.create(true).truncate(true);
        } else {
            options.append(true);
        }
        options.open(&part)?.write_all(&data)
    };
    write().map_err(|e| tf!("写入本地文件失败: {}", e))?;
    t.done += data.len() as u64;
    if t.done >= t.total {
        fs::rename(&part, &t.local).map_err(|e| tf!("保存失败: {}", e))?;
        return Ok(true);
    }
    if data.is_empty() {
        return Err(tr("服务器返回了空数据块").into());
    }
    Ok(false)
}

impl Session {
    /// 没有进行中的传输时开始下一个
    pub fn pump_transfers(&mut self) {
        if self.transfers.list.iter().any(|t| t.state == State::Active) {
            return;
        }
        let next = self
            .transfers
            .list
            .iter_mut()
            .find(|t| t.state == State::Waiting);
        if let Some(t) = next {
            t.state = State::Active;
            let id = t.id;
            self.send_block(id);
        }
    }

    fn send_block(&mut self, id: u64) {
        let Some(t) = self.transfers.get(id) else {
            return;
        };
        let request = if t.upload {
            let data = match read_block(&t.local, t.done) {
                Ok(d) => d,
                Err(e) => return self.fail_transfer(id, tf!("读取本地文件失败: {}", e)),
            };
            let end = t.done + data.len() as u64;
            // 文件在上传过程中变短或变长
            if end > t.total || (data.is_empty() && end < t.total) {
                return self.fail_transfer(id, tr("本地文件在上传过程中发生了变化").into());
            }
            t.in_flight = data.len() as u64;
            Request::FileUpload {
                path: t.remote.clone(),
                id: t.token.clone(),
                offset: t.done,
                data: STANDARD.encode(data),
                done: end == t.total,
                overwrite: t.overwrite,
            }
        } else {
            Request::FileDownload {
                path: t.remote.clone(),
                offset: t.done,
            }
        };
        self.send(request, Tag::Transfer(id));
    }

    /// 处理一个数据块的回复
    pub fn transfer_replied(&mut self, id: u64, chunk: Option<FileChunk>) {
        let Some(t) = self.transfers.get(id) else {
            return;
        };
        if t.state != State::Active {
            return;
        }
        let finished = if t.upload {
            t.done += t.in_flight;
            Ok(t.done >= t.total)
        } else {
            match &chunk {
                Some(c) => store_block(t, c),
                None => Err(tr("服务器响应异常").into()),
            }
        };
        match finished {
            Err(e) => self.fail_transfer(id, e),
            Ok(false) => self.send_block(id),
            Ok(true) => {
                t.state = State::Done;
                let upload = t.upload;
                let name = t.remote.rsplit('/').next().unwrap_or("").to_string();
                let verb = if upload { tr("上传") } else { tr("下载") };
                self.toast(ToastKind::Success, tf!("{}完成：{}", verb, name));
                if upload && self.data.contains_key(&Slot::Files) {
                    self.reload(Slot::Files);
                }
                self.pump_transfers();
            }
        }
    }

    pub fn fail_transfer(&mut self, id: u64, error: String) {
        let Some(t) = self.transfers.get(id) else {
            return;
        };
        if t.state.finished() {
            return;
        }
        t.state = State::Failed(error.clone());
        let name = t.remote.rsplit('/').next().unwrap_or("").to_string();
        self.cleanup(id);
        self.toast(ToastKind::Error, tf!("传输 {} 失败：{}", name, error));
        self.pump_transfers();
    }

    pub fn cancel_transfer(&mut self, id: u64) {
        let Some(t) = self.transfers.get(id) else {
            return;
        };
        if t.state.finished() {
            return;
        }
        t.state = State::Cancelled;
        self.cleanup(id);
        self.pump_transfers();
    }

    /// 删除两端的半成品
    fn cleanup(&mut self, id: u64) {
        let Some(t) = self.transfers.get(id) else {
            return;
        };
        if t.upload {
            let op = FileOp::AbortUpload {
                path: t.remote.clone(),
                id: t.token.clone(),
            };
            if t.done > 0 || t.in_flight > 0 {
                self.send(Request::FileOperate(op), Tag::Ignore);
            }
        } else {
            let _ = fs::remove_file(partial(&t.local));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_blocks_are_assembled_and_checked() {
        let dir = std::env::temp_dir().join(format!("ops-dl-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut list = Transfers::default();
        list.download("/srv/a.bin".into(), dir.join("a.bin"), 6);
        let t = &mut list.list[0];
        let chunk = |offset: u64, data: &[u8], modified| FileChunk {
            data: STANDARD.encode(data),
            offset,
            size: 6,
            modified,
        };
        assert_eq!(store_block(t, &chunk(0, b"abc", 1)), Ok(false));
        assert!(!dir.join("a.bin").exists());
        assert!(store_block(t, &chunk(0, b"abc", 1)).is_err());
        assert!(store_block(t, &chunk(3, b"def", 2)).is_err());
        assert_eq!(store_block(t, &chunk(3, b"def", 1)), Ok(true));
        assert_eq!(fs::read(dir.join("a.bin")).unwrap(), b"abcdef");
        assert!(!partial(&dir.join("a.bin")).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
