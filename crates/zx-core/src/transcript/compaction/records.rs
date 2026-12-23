//! 记录一次摘要：请求之前记下它的开始，之后记下结果或失败；
//! 以及每条记录在追加时与打开会话记录时都遵守的规则。

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::{
    CompactionEntry, CompactionFailedEntry, CompactionPlan, CompactionStartedEntry, CompactionSummary, SummarizedBy,
};
use crate::ai::{AssistantMessage, Message, Usage};
use crate::transcript::{Entry, EntryKind, Transcript};

impl Transcript {
    /// 在请求摘要之前持久化开始记录，写明由谁做摘要。计划与分支不符时失败，什么都不写。
    pub(crate) async fn append_compaction_started(&mut self, plan: CompactionPlan) -> Result<String> {
        self.append(EntryKind::CompactionStarted(CompactionStartedEntry {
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
        self.append(EntryKind::Compaction(CompactionEntry {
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
        self.append(EntryKind::CompactionFailed(CompactionFailedEntry {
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
            .find_map(|(position, entry)| match &entry.kind {
                EntryKind::CompactionStarted(started) if entry.id == id => Some((position, started)),
                _ => None,
            })
            .ok_or_else(|| anyhow!("compaction {id} is not on this branch"))
    }

    /// 同 [`Self::compaction_start_on`]，用于仍在进行中的摘要：`path` 上既没有它的结果，
    /// 也没有它的失败。
    fn open_compaction_on<'s>(path: &[&'s Entry], id: &str) -> Result<(usize, &'s CompactionStartedEntry)> {
        let found = Self::compaction_start_on(path, id)?;
        ensure!(
            !path.iter().any(|entry| match &entry.kind {
                EntryKind::Compaction(done) => done.compaction_id == id,
                EntryKind::CompactionFailed(failed) => failed.compaction_id == id,
                EntryKind::Message(_)
                | EntryKind::ContextEdit(_)
                | EntryKind::CompactionStarted(_)
                | EntryKind::RequestConfig(_)
                | EntryKind::RequestStarted(_)
                | EntryKind::ToolCallStarted(_)
                | EntryKind::Custom(_)
                | EntryKind::CustomMessage(_)
                | EntryKind::Name(_) => false,
            }),
            "compaction {id} already finished"
        );
        Ok(found)
    }

    /// 摘要的开始记录在记录时遵守的规则：做摘要的摘要器有名字，计划与分支相符。
    pub(in crate::transcript) fn validate_compaction_start(
        &self,
        id: &str,
        parent: Option<&str>,
        start: &CompactionStartedEntry,
    ) -> Result<()> {
        match &start.by {
            // 请求的模型与输出上限在它的请求配置里，请求配置有自己的规则。
            SummarizedBy::Request { .. } => {}
            SummarizedBy::Summarizer(name) => {
                ensure!(!name.trim().is_empty(), "compaction {id}: the summarizer has no name");
            }
        }
        let source = self
            .compaction_source(parent, &start.first_kept_entry_id)
            .with_context(|| format!("compaction {id}"))?;
        ensure!(
            source.iter().any(|item| !matches!(item.message, Message::System(_))),
            "compaction {id}: no old messages to compact"
        );
        ensure!(
            source.iter().map(|item| &item.entry_id).eq(&start.source_entry_ids),
            "compaction {id}: its sources are not the records before its boundary"
        );
        if let Some(kept) = &start.kept_input_entry_id {
            let latest = source
                .iter()
                .rev()
                .find(|item| matches!(item.message, Message::User(_)));
            ensure!(
                latest.is_some_and(|item| item.entry_id == *kept),
                "compaction {id}: the input it keeps, {kept}, is not the latest input before its boundary"
            );
        }
        Ok(())
    }

    /// 摘要结果遵守的规则：摘要在这条分支上仍在进行中，期间没有来源被修正，摘要只引用它读过的内容。
    pub(in crate::transcript) fn validate_compaction(
        &self,
        parent: Option<&str>,
        done: &CompactionEntry,
    ) -> Result<()> {
        let path = self.branch_path_from(parent);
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
    pub(in crate::transcript) fn validate_compaction_failure(
        &self,
        parent: Option<&str>,
        failed: &CompactionFailedEntry,
    ) -> Result<()> {
        Self::open_compaction_on(&self.branch_path_from(parent), &failed.compaction_id)?;
        Ok(())
    }
}
