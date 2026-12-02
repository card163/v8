//! 任务失败告警（Webhook）。

use crate::exec;
use anyhow::{bail, Result};
use ops_proto::{Job, Run};
use serde_json::{json, Value};
use std::time::Duration;

fn host(url: &str) -> &str {
    url.split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
}

/// 按机器人类型组织消息体
pub fn payload(url: &str, server: &str, job: &Job, run: &Run) -> Value {
    let ok = run.status == ops_proto::RunStatus::Success;
    let kind = if ok { "通知" } else { "告警" };
    let text = format!(
        "opsd 任务{kind}\n服务器: {server}\n任务: {}\n记录: #{}（第 {} 次尝试）\n结果: {:?} {}",
        job.name, run.id, run.attempt, run.status, run.message
    );
    match host(url) {
        "oapi.dingtalk.com" | "qyapi.weixin.qq.com" => {
            json!({ "msgtype": "text", "text": { "content": text } })
        }
        "open.feishu.cn" | "open.larksuite.com" => {
            json!({ "msg_type": "text", "content": { "text": text } })
        }
        _ => json!({
            "event": if ok { "job_succeeded" } else { "job_failed" },
            "server": server,
            "job_id": job.id,
            "job_name": job.name,
            "run_id": run.id,
            "attempt": run.attempt,
            "status": format!("{:?}", run.status),
            "message": run.message,
            "text": text,
        }),
    }
}

pub async fn send(url: &str, body: &Value) -> Result<()> {
    let mut cmd = exec::command("curl")?;
    cmd.args([
        "-q",
        "--silent",
        "--show-error",
        "--fail",
        "--proto",
        "=http,https",
        "--max-time",
        "15",
        "--config",
        "-",
    ]);
    // 地址中通常带有机器人密钥，经标准输入传递
    let body = serde_json::to_string(body)?;
    let config = exec::curl_config([
        ("header", "Content-Type: application/json"),
        ("data-binary", body.as_str()),
        ("url", url),
    ]);
    let out = exec::run_command(cmd, Some(config), Duration::from_secs(20)).await?;
    if !out.success {
        // 不回显地址，其中通常带有机器人密钥
        bail!("通知发送失败（curl 退出码 {:?}）", out.code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ops_proto::{RunStatus, Trigger};

    #[test]
    fn robot_formats() {
        let job = Job {
            name: "备份".into(),
            ..Job::default()
        };
        let run = Run {
            id: 7,
            job_id: String::new(),
            job_name: job.name.clone(),
            trigger: Trigger::Manual,
            params: String::new(),
            status: RunStatus::Failed,
            exit_code: Some(1),
            attempt: 1,
            queued_at: 0,
            started_at: None,
            finished_at: None,
            message: "退出码 1".into(),
        };
        let ding = payload(
            "https://oapi.dingtalk.com/robot/send?access_token=x",
            "web1",
            &job,
            &run,
        );
        assert!(ding["text"]["content"].as_str().unwrap().contains("备份"));
        let feishu = payload(
            "https://open.feishu.cn/open-apis/bot/v2/hook/x",
            "s",
            &job,
            &run,
        );
        assert_eq!(feishu["msg_type"], "text");
        let other = payload("http://example.test/hook", "s", &job, &run);
        assert_eq!(other["run_id"], 7);
        assert_eq!(other["event"], "job_failed");
        let mut done = run.clone();
        done.status = RunStatus::Success;
        let ok = payload("http://example.test/hook", "s", &job, &done);
        assert_eq!(ok["event"], "job_succeeded");
        assert!(ok["text"].as_str().unwrap().contains("任务通知"));
    }
}
