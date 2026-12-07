//! 右侧面板中的标签页：表单、日志、输出与历史通知可同时打开多个。

use crate::app::{LogView, Output, TaskPanel};
use crate::ui::files::{FileEditor, ImageView};
use crate::ui::sites::SiteEditor;
use crate::ui::Modal;
use ops_client::i18n::tr;

pub enum Content {
    Form(Box<Modal>),
    Log(Box<LogView>),
    Output(Box<Output>),
    Notices,
    /// 软件任务队列
    Tasks(Box<TaskPanel>),
    /// 单个站点的设置
    Site(Box<SiteEditor>),
    /// 文本文件编辑
    File(Box<FileEditor>),
    /// 图片预览
    Image(Box<ImageView>),
    Trash,
    Transfers,
    /// 对象存储挂载
    Storage,
}

pub struct Pane {
    pub id: u64,
    /// 相同标识的面板只开一个；`None` 表示每次都新开
    pub key: Option<String>,
    pub content: Content,
    /// 表单提交失败的原因
    pub error: Option<String>,
    /// 表单打开时的内容，用于判断是否修改过
    initial: String,
}

impl Pane {
    pub fn title(&self) -> String {
        match &self.content {
            Content::Form(form) => form.title(),
            Content::Log(view) => view.title(),
            Content::Output(out) => out.title.clone(),
            Content::Notices => tr("历史通知").into(),
            Content::Tasks(_) => tr("任务队列").into(),
            Content::Site(editor) => editor.title(),
            Content::File(editor) => editor.title(),
            Content::Image(view) => view.title(),
            Content::Trash => tr("回收站").into(),
            Content::Transfers => tr("传输列表").into(),
            Content::Storage => tr("对象存储").into(),
        }
    }

    /// 表单中有尚未提交的修改
    pub fn dirty(&self) -> bool {
        match &self.content {
            Content::Form(f) => f.signature() != self.initial,
            Content::Site(editor) => editor.dirty(),
            Content::File(editor) => editor.dirty(),
            _ => false,
        }
    }
}

#[derive(Default)]
pub struct Dock {
    pub panes: Vec<Pane>,
    pub active: u64,
    /// 面板是否展开显示
    pub open: bool,
    pub maximized: bool,
    /// 标签栏最近一次滚动到的标签
    pub revealed: u64,
    next: u64,
}

impl Dock {
    /// 打开面板；相同标识的已存在时切换过去，保留其中已填写的内容
    pub fn open(&mut self, key: Option<String>, content: Content) -> u64 {
        self.open = true;
        if let Some(existing) = key.as_ref().and_then(|k| self.find_key(k)) {
            self.active = existing;
            return existing;
        }
        self.next += 1;
        let initial = match &content {
            Content::Form(f) => f.signature(),
            _ => String::new(),
        };
        self.panes.push(Pane {
            id: self.next,
            key,
            content,
            error: None,
            initial,
        });
        self.active = self.next;
        self.next
    }

    fn find_key(&self, key: &str) -> Option<u64> {
        self.panes
            .iter()
            .find(|p| p.key.as_deref() == Some(key))
            .map(|p| p.id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    /// 当前可见的面板
    pub fn visible(&self) -> Option<&Pane> {
        self.panes.iter().find(|p| self.open && p.id == self.active)
    }

    pub fn close(&mut self, id: u64) {
        let Some(index) = self.panes.iter().position(|p| p.id == id) else {
            return;
        };
        self.panes.remove(index);
        if self.active == id {
            // 优先切到右侧相邻的标签
            let next = self.panes.get(index).or_else(|| self.panes.last());
            self.active = next.map_or(0, |p| p.id);
        }
        if self.panes.is_empty() {
            self.open = false;
            self.maximized = false;
        }
    }

    pub fn has_drafts(&self) -> bool {
        self.panes.iter().any(Pane::dirty)
    }

    pub fn file_mut(&mut self, path: &str) -> Option<&mut FileEditor> {
        self.panes.iter_mut().find_map(|p| match &mut p.content {
            Content::File(v) if v.path == path => Some(v.as_mut()),
            _ => None,
        })
    }

    pub fn image_mut(&mut self, path: &str) -> Option<&mut ImageView> {
        self.panes.iter_mut().find_map(|p| match &mut p.content {
            Content::Image(v) if v.path == path => Some(v.as_mut()),
            _ => None,
        })
    }

    pub fn site_mut(&mut self, path: &str) -> Option<&mut SiteEditor> {
        self.panes.iter_mut().find_map(|p| match &mut p.content {
            Content::Site(v) if v.path == path => Some(v.as_mut()),
            _ => None,
        })
    }

    pub fn tasks_mut(&mut self) -> Option<&mut TaskPanel> {
        self.panes.iter_mut().find_map(|p| match &mut p.content {
            Content::Tasks(v) => Some(v.as_mut()),
            _ => None,
        })
    }

    pub fn log_mut(&mut self, run_id: i64) -> Option<&mut LogView> {
        self.panes.iter_mut().find_map(|p| match &mut p.content {
            Content::Log(v) if v.run_id == run_id => Some(v.as_mut()),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(name: &str) -> Content {
        Content::Form(Box::new(Modal::NewDatabase(name.into())))
    }

    #[test]
    fn tabs_are_deduplicated_and_closed_in_order() {
        let mut dock = Dock::default();
        let a = dock.open(Some("a".into()), database(""));
        let b = dock.open(None, Content::Notices);
        let c = dock.open(None, Content::Notices);
        assert_eq!(dock.panes.len(), 3);
        // 重复打开只切换，不覆盖已填内容
        if let Some(Pane {
            content: Content::Form(f),
            ..
        }) = dock.get_mut(a)
        {
            **f = Modal::NewDatabase("typed".into());
        }
        assert_eq!(dock.open(Some("a".into()), database("")), a);
        assert!(dock.has_drafts());
        dock.close(a);
        assert_eq!(dock.active, b);
        assert!(!dock.has_drafts());
        dock.active = c;
        dock.close(c);
        assert_eq!(dock.active, b);
        dock.close(b);
        assert!(!dock.open && dock.panes.is_empty());
    }
}
