//! 记录一次摘要：请求之前记下它的开始，之后记下结果或失败；
//! 以及每条记录在追加时与打开会话记录时都遵守的规则。

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::{
    CompactionEntry, CompactionFailedEntry, CompactionPlan, CompactionStartedEntry, CompactionSummary, SummarizedBy,
};
use crate::ai::{AssistantMessage, Message, Usage};
use crate::time::now_ms;
use crate::transcript::{Entry, Transcript};

impl Transcript {
    /// 在请求摘要之前持久化开始记录，写明由谁做摘要。计划与分支不符时失败，什么都不写。
    pub(crate) async fn append_compaction_started(&mut self, plan: CompactionPlan) -> Result<String> {
        self.append(Entry::CompactionStarted(CompactionStartedEntry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            first_kept_entry_id: plan.first_kept_entry_id,
            kept_input_entry_id: plan.kept_input_entry_id,
            source_entry_ids: plan.source_entry_ids,
            by: plan.by,
            input_bytes: plan.input_bytes,
        }))
        .await
    }

    /// 提交摘要的结果，校验方式与加载时相同：这次摘要在这条分支上并非进行中时，报错且什么都不写。
    /// 先持久化，再改投影。
    pub(crate) async fn append_compaction(
        &mut self,
        compaction_id: &str,
        summary: CompactionSummary,
        usage: Usage,
    ) -> Result<String> {
        self.append(Entry::Compaction(CompactionEntry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            compaction_id: compaction_id.into(),
            summary,
            usage,
        }))
        .await
    }

    /// 记录一次失败的摘要，不替换当前的投影。
    pub(crate) async fn append_compaction_failed(
        &mut self,
        compaction_id: &str,
        error: String,
        usage: Usage,
        response: Option<AssistantMessage>,
    ) -> Result<String> {
        self.append(Entry::CompactionFailed(CompactionFailedEntry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            compaction_id: compaction_id.into(),
            error,
            usage,
            response,
        }))
        .await
    }

    /// 摘要 `id` 的开始记录及其在 `path` 上的位置。摘要不是在这条分支上开始的时报错。
    pub(in crate::transcript) fn compaction_start_on<'s>(
        path: &[&'s Entry],
        id: &str,
    ) -> Result<(usize, &'s CompactionStartedEntry)> {
        path.iter()
            .enumerate()
            .find_map(|(position, entry)| match entry {
                Entry::CompactionStarted(started) if started.id == id => Some((position, started)),
                _ => None,
            })
            .ok_or_else(|| anyhow!("compaction {id} is not on this branch"))
    }

    /// 同 [`Self::compaction_start_on`]，用于仍在进行中的摘要：`path` 上既没有它的结果，
    /// 也没有它的失败。
    fn open_compaction_on<'s>(path: &[&'s Entry], id: &str) -> Result<(usize, &'s CompactionStartedEntry)> {
        let found = Self::compaction_start_on(path, id)?;
        ensure!(
            !path.iter().any(|entry| match entry {
                Entry::Compaction(done) => done.compaction_id == id,
                Entry::CompactionFailed(failed) => failed.compaction_id == id,
                Entry::Message(_)
                | Entry::ContextEdit(_)
                | Entry::CompactionStarted(_)
                | Entry::RequestConfig(_)
                | Entry::RequestStarted(_)
                | Entry::ToolCallStarted(_)
                | Entry::Custom(_)
                | Entry::CustomMessage(_)
                | Entry::Name(_) => false,
            }),
            "compaction {id} already finished"
        );
        Ok(found)
    }

    /// 摘要的开始记录在记录时遵守的规则：做摘要的摘要器有名字，计划与分支相符。
    pub(in crate::transcript) fn validate_compaction_start(&self, start: &CompactionStartedEntry) -> Result<()> {
        match &start.by {
            // 请求的模型与输出上限在它的请求配置里，请求配置有自己的规则。
            SummarizedBy::Request { .. } => {}
            SummarizedBy::Summarizer(name) => ensure!(
                !name.trim().is_empty(),
                "compaction {}: the summarizer has no name",
                start.id
            ),
        }
        let source = self
            .compaction_source(start.parent_id.as_deref(), &start.first_kept_entry_id)
            .with_context(|| format!("compaction {}", start.id))?;
        ensure!(
            source.iter().any(|item| !matches!(item.message, Message::System(_))),
            "compaction {}: no old messages to compact",
            start.id
        );
        ensure!(
            source.iter().map(|item| &item.entry_id).eq(&start.source_entry_ids),
            "compaction {}: its sources are not the records before its boundary",
            start.id
        );
        if let Some(kept) = &start.kept_input_entry_id {
            let latest = source
                .iter()
                .rev()
                .find(|item| matches!(item.message, Message::User(_)));
            ensure!(
                latest.is_some_and(|item| item.entry_id == *kept),
                "compaction {}: the input it keeps, {kept}, is not the latest input before its boundary",
                start.id
            );
        }
        Ok(())
    }

    /// 摘要结果遵守的规则：摘要在这条分支上仍在进行中，期间没有来源被修正，摘要只引用它读过的内容。
    pub(in crate::transcript) fn validate_compaction(&self, done: &CompactionEntry) -> Result<()> {
        let path = self.branch_path_from(done.parent_id.as_deref());
        let (position, started) = Self::open_compaction_on(&path, &done.compaction_id)?;
        if let Some(corrected) = Self::corrected_source(&path[position + 1..], &started.source_entry_ids) {
            bail!(
                "compaction {}: source {corrected} was corrected during the summary request",
                done.compaction_id
            );
        }
        done.summary.validate(&started.source_entry_ids)
    }

    /// 摘要失败遵守的规则：摘要在这条分支上仍在进行中。
    pub(in crate::transcript) fn validate_compaction_failure(&self, failed: &CompactionFailedEntry) -> Result<()> {
        let path = self.branch_path_from(failed.parent_id.as_deref());
        Self::open_compaction_on(&path, &failed.compaction_id)?;
        Ok(())
    }
}
