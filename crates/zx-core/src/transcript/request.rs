//! 请求配置的变化与每次请求的检查点。

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CompactionStartedEntry, Entry, SummarizedBy, Transcript, summary_input, summary_messages};
use crate::ai::{Message, Reasoning, Request, ToolDef};
use crate::time::now_ms;

/// 请求中不涉密的字段。认证与传输用的凭据不记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestConfig {
    pub provider: String,
    pub model: String,
    pub tools: Vec<ToolDef>,
    pub max_tokens: Option<u32>,
    /// 请求的推理强度，未设置时没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    /// 请求的提示缓存键，未设置时没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    /// 模型是否接受图片，它决定请求在图片的位置发了什么（[`Request::takes_images`]）；不接受时没
    /// 有。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub takes_images: bool,
    pub provider_options: Value,
}

/// 从这里起请求使用的配置。只在任一字段与分支上最近的配置不同时才记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestConfigEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    pub config: RequestConfig,
}

/// 检查点记录的是哪一次请求（名称同 `request_start` 事件的 `kind`），
/// 以及怎样在不复制整份会话记录的情况下重建它的消息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum RequestSource {
    /// 任务请求：取这个请求条目的父条目处的投影，而不是当前叶子处的。
    Task,
    /// 摘要请求：摘要读的内容，即摘要开始时边界之前的上下文，带着请求的时间戳。
    Summary {
        compaction_id: String,
        system_timestamp: u64,
        user_timestamp: u64,
    },
}

/// 即将发送的模型请求：它的配置，以及怎样重建它的消息。
///
/// 在 `Provider::stream` 之前写入。没有响应说明发送结果不明；
/// 单凭这条记录无法证明远端服务器接受了请求。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestStartedEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    pub config_id: String,
    pub source: RequestSource,
}

impl Transcript {
    /// 在调用模型之前持久化配置的变化与请求检查点；任何失败都会阻止这次请求。
    /// 检查点记录的是怎样重建消息，而不是消息本身：调用方发送 `source` 指明的消息，以当前叶子为准。
    pub(crate) async fn record_request(
        &mut self,
        request: &Request,
        provider: &str,
        provider_options: Value,
        source: RequestSource,
    ) -> Result<String> {
        let config = RequestConfig {
            provider: provider.into(),
            model: request.model.clone(),
            tools: request.tools.clone(),
            max_tokens: request.max_tokens,
            reasoning: request.reasoning,
            cache_key: request.cache_key.clone(),
            takes_images: request.takes_images,
            provider_options,
        };
        let unchanged = self
            .request_config_at(self.leaf.as_deref())
            .filter(|entry| entry.config == config)
            .map(|entry| entry.id.clone());
        let config_id = match unchanged {
            Some(id) => id,
            None => {
                self.append(Entry::RequestConfig(RequestConfigEntry {
                    id: self.new_id(),
                    parent_id: self.leaf.clone(),
                    timestamp: now_ms(),
                    config,
                }))
                .await?
            }
        };
        self.append(Entry::RequestStarted(RequestStartedEntry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            config_id,
            source,
        }))
        .await
    }

    /// 还原历史上某个发送检查点处与 provider 无关的确切请求，包括工具定义，
    /// 以及之后的修正或换模型之前的模型与选项。
    pub fn replay_request(&self, id: &str) -> Result<(RequestConfig, Request)> {
        let Some(Entry::RequestStarted(started)) = self.get(id) else {
            bail!("request entry {id:?} not found");
        };
        let config = self.request_config(&started.config_id)?.clone();
        let request = Request {
            model: config.model.clone(),
            messages: self.request_messages(&started.source, started.parent_id.as_deref())?,
            tools: config.tools.clone(),
            max_tokens: config.max_tokens,
            reasoning: config.reasoning,
            cache_key: config.cache_key.clone(),
            takes_images: config.takes_images,
        };
        Ok((config, request))
    }

    /// 条目 `id` 处生效的请求配置：它所在分支上最近的那个，也就是在那里记录的每个请求所指的配置。
    fn request_config_at(&self, id: Option<&str>) -> Option<&RequestConfigEntry> {
        let position = self.request_configs[*self.index.get(id?)?]?;
        match &self.entries[position] {
            Entry::RequestConfig(entry) => Some(entry),
            _ => None,
        }
    }

    fn request_config(&self, id: &str) -> Result<&RequestConfig> {
        match self.get(id) {
            Some(Entry::RequestConfig(entry)) => Ok(&entry.config),
            _ => bail!("request config {id:?} not found"),
        }
    }

    /// 请求配置遵守的规则：写明 provider 与模型。
    pub(super) fn validate_request_config(entry: &RequestConfigEntry) -> Result<()> {
        ensure!(
            !entry.config.model.trim().is_empty() && !entry.config.provider.trim().is_empty(),
            "request configuration {}: the model or the provider is empty",
            entry.id
        );
        Ok(())
    }

    /// 请求检查点遵守的规则：它的配置是它所在分支上生效的那个，
    /// 与 [`Transcript::record_request`] 记录的一致；如果它请求的是一份摘要（由内核自己的请求来
    /// 做），那次摘要在它的分支上。
    pub(super) fn validate_request_start(&self, started: &RequestStartedEntry) -> Result<()> {
        let parent = started.parent_id.as_deref();
        ensure!(
            self.request_config_at(parent)
                .is_some_and(|config| config.id == started.config_id),
            "request config {} is not the one in force on this branch",
            started.config_id
        );
        // 只检查可能失败的：投影总能构建出来，而为每条请求记录构建一次投影，
        // 会让每条记录都克隆一遍分支上的消息。
        if let RequestSource::Summary { compaction_id, .. } = &started.source {
            let (_, start) = Self::compaction_start_on(&self.branch_path_from(parent), compaction_id)?;
            Self::summary_instructions(start)?;
        }
        Ok(())
    }

    /// 为开始于 `start` 的摘要做摘要的那次请求的说明。由宿主的摘要器来做时报错：
    /// 这时会话记录里没有它的请求。
    fn summary_instructions(start: &CompactionStartedEntry) -> Result<&str> {
        match &start.by {
            SummarizedBy::Request { instructions } => Ok(instructions),
            SummarizedBy::Summarizer(name) => {
                bail!("compaction {} is summarized by {name:?}, not by a request", start.id)
            }
        }
    }

    fn request_messages(&self, source: &RequestSource, parent: Option<&str>) -> Result<Vec<Message>> {
        match source {
            RequestSource::Task => Ok(self
                .projection_at(parent)
                .into_iter()
                .map(|item| item.message)
                .collect()),
            RequestSource::Summary {
                compaction_id,
                system_timestamp,
                user_timestamp,
            } => {
                let (_, start) = Self::compaction_start_on(&self.branch_path_from(parent), compaction_id)?;
                let reading = self
                    .summary_reading(start.parent_id.as_deref(), &start.first_kept_entry_id)
                    .with_context(|| format!("compaction {compaction_id}"))?;
                Ok(summary_messages(
                    Self::summary_instructions(start)?,
                    summary_input(&reading)?,
                    *system_timestamp,
                    *user_timestamp,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::transcript::test_support::{header, loaded, records_of};

    /// 只指定了 `model` 的请求。
    fn request_for(model: &str) -> Request {
        Request::new(model, vec![])
    }

    /// `transcript` 记录的请求配置的 ID，最早的在前。
    fn config_ids(transcript: &Transcript) -> Vec<String> {
        transcript
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::RequestConfig(entry) => Some(entry.id.clone()),
                _ => None,
            })
            .collect()
    }

    /// 一旦 `parent` 之后的请求检查点指明配置 `config`，`transcript` 的各条记录为什么无法加载。
    fn refusal_of_a_request(transcript: &Transcript, parent: &str, config: &str) -> String {
        let mut records = records_of(transcript);
        records.push(
            json!({"type":"request_started", "id":"invalid", "parentId":parent,
            "timestamp":0, "configId":config, "source":{"kind":"task"}})
            .to_string(),
        );
        let error = Transcript::snapshot(loaded(transcript.header().clone(), records))
            .err()
            .expect("the request must be refused");
        format!("{error:#}")
    }

    #[tokio::test]
    async fn a_task_request_is_recorded_as_its_kind() {
        let mut transcript = Transcript::in_memory(header());

        let id = transcript
            .record_request(&request_for("first"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();

        let line = serde_json::to_value(transcript.get(&id).unwrap()).unwrap();
        assert_eq!(line["source"], json!({"kind": "task"}));
    }

    #[tokio::test]
    async fn request_configuration_indexes_keep_branches_separate_when_replaying() {
        let mut transcript = Transcript::in_memory(header());
        let first = transcript
            .record_request(&request_for("first"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        transcript
            .record_request(&request_for("other"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        let foreign = config_ids(&transcript).pop().unwrap();
        transcript.branch(Some(&first)).unwrap();
        let last = transcript
            .record_request(&request_for("first"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        assert_eq!(config_ids(&transcript).len(), 2, "the branch reuses its configuration");

        let error = refusal_of_a_request(&transcript, &last, &foreign);

        assert!(error.contains("is not the one in force on this branch"), "{error}");
    }

    #[tokio::test]
    async fn a_request_names_the_configuration_in_force_not_an_earlier_one_of_its_branch() {
        let mut transcript = Transcript::in_memory(header());
        transcript
            .record_request(&request_for("first"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        let last = transcript
            .record_request(&request_for("other"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        let configs = config_ids(&transcript);
        assert_eq!(configs.len(), 2);

        let error = refusal_of_a_request(&transcript, &last, &configs[0]);

        assert!(error.contains("is not the one in force on this branch"), "{error}");
    }

    #[tokio::test]
    async fn whether_the_model_took_images_is_recorded_and_replayed() {
        let mut transcript = Transcript::in_memory(header());
        let seeing = Request {
            takes_images: true,
            ..request_for("m")
        };
        let blind = transcript
            .record_request(&request_for("m"), "p", json!({}), RequestSource::Task)
            .await
            .unwrap();
        let id = transcript
            .record_request(&seeing, "p", json!({}), RequestSource::Task)
            .await
            .unwrap();

        assert_eq!(
            config_ids(&transcript).len(),
            2,
            "a change of it is a new configuration"
        );
        let configs: Vec<Value> = transcript
            .entries()
            .iter()
            .filter(|entry| matches!(entry, Entry::RequestConfig(_)))
            .map(|entry| serde_json::to_value(entry).unwrap())
            .collect();
        assert_eq!(configs[0]["config"].get("takesImages"), None, "absent when false");
        assert_eq!(configs[1]["config"]["takesImages"], json!(true));
        assert!(!transcript.replay_request(&blind).unwrap().1.takes_images);
        assert!(transcript.replay_request(&id).unwrap().1.takes_images);
    }
}
