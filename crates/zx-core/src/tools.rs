//! 工具接口、会话的工具，以及一次运行声明其中哪些。

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::ai::{Image, ToolDef, Usage};
use crate::sync::lock;
use crate::text::prefix_within;

/// 会话的工具，按模型调用它们的名字查找。每个工具在创建工具箱时声明一次自己：请求声明的内容、
/// 检查参数所依据的 schema、调用怎样运行与记录，都来自这一次声明。
#[derive(Default)]
pub(crate) struct Toolbox {
    /// 按请求声明它们的顺序。
    tools: Vec<Declared>,
}

/// 一个工具，以及它在创建工具箱时声明的内容。
pub(crate) struct Declared {
    pub(crate) tool: Arc<dyn Tool>,
    definition: ToolDef,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) effects: Effects,
    /// 声明的参数 schema，已编译。
    #[cfg(feature = "json-schema")]
    schema: jsonschema::Validator,
}

impl Toolbox {
    /// 检查循环所依赖的条件：模型按工具声明的名字调用它们，所以每个工具必须声明它被调用时的名字，
    /// 且不能有两个重名；开启 `json-schema` feature 时，每个声明的参数 schema 都必须是 JSON
    /// Schema。工具的 `name`、`definition`、`execution_mode` 与 `effects` 不能 panic；
    /// 这里会试调它们，这样 panic 会拒绝这个工具，而不是在运行中逃逸。
    pub(crate) fn new(tools: Vec<Arc<dyn Tool>>) -> Result<Self, String> {
        let mut declared: Vec<Declared> = Vec::with_capacity(tools.len());
        for (index, tool) in tools.into_iter().enumerate() {
            let described = std::panic::catch_unwind(AssertUnwindSafe(|| {
                (
                    tool.name().to_string(),
                    tool.definition(),
                    tool.execution_mode(),
                    tool.effects(),
                )
            }));
            let Ok((name, definition, execution_mode, effects)) = described else {
                return Err(format!("tool {index} panicked while describing itself"));
            };
            if definition.name != name {
                return Err(format!(
                    "tool {name:?} declares itself as {:?}; the model calls a tool by the name it declares",
                    definition.name
                ));
            }
            if declared.iter().any(|other| other.definition.name == name) {
                return Err(format!("more than one tool is named {name:?}"));
            }
            #[cfg(feature = "json-schema")]
            let schema = jsonschema::validator_for(&definition.parameters)
                .map_err(|error| format!("tool {name:?} has an invalid parameter schema: {error}"))?;
            declared.push(Declared {
                tool,
                definition,
                execution_mode,
                effects,
                #[cfg(feature = "json-schema")]
                schema,
            });
        }
        Ok(Self { tools: declared })
    }

    /// 模型调用各工具所用的名字，按请求声明它们的顺序。
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|declared| declared.definition.name.as_str())
    }

    /// 模型称为 `name` 的工具，以及它声明的与其他调用一起时怎样运行、会改变什么。
    pub(crate) fn declared(&self, name: &str) -> Option<&Declared> {
        self.tools.iter().find(|declared| declared.definition.name == name)
    }

    /// 模型称为 `name` 的工具声明自己会改变什么。
    pub(crate) fn effects(&self, name: &str) -> Option<Effects> {
        self.declared(name).map(|declared| declared.effects)
    }

    /// `active` 提供的工具的声明，供请求使用。
    pub(crate) fn definitions(&self, active: &ActiveTools) -> Vec<ToolDef> {
        self.tools
            .iter()
            .map(|declared| &declared.definition)
            .filter(|definition| active.is_active(&definition.name))
            .cloned()
            .collect()
    }

    /// `arguments` 为什么不符合名为 `name` 的工具声明的参数 schema（如果不符合），以出错的参数开头，
    /// 例如 `edits/0/oldText`。
    #[cfg(feature = "json-schema")]
    pub(crate) fn schema_mismatch(&self, name: &str, arguments: &Value) -> Option<String> {
        let error = self.declared(name)?.schema.validate(arguments).err()?;
        // 整个参数对象不对时（缺少参数、多了参数）没有路径，错误自己说明是哪个参数。
        let argument = error.instance_path().as_str().trim_start_matches('/');
        Some(if argument.is_empty() {
            error.to_string()
        } else {
            format!("{argument}: {error}")
        })
    }

    /// 没有 `json-schema` feature 时，不与声明的 schema 比较：每个工具自己检查参数。
    #[cfg(not(feature = "json-schema"))]
    #[expect(
        clippy::unused_self,
        reason = "the same signature as with the feature, so that callers need no cfg"
    )]
    pub(crate) fn schema_mismatch(&self, _name: &str, _arguments: &Value) -> Option<String> {
        None
    }
}

/// 向模型提供配置的工具中的哪些（pi: `setActiveTools`）。由循环、宿主与钩子共享：
/// 修改对下一次请求生效，运行中途也一样，请求审计记录每次请求声明的工具。默认所有配置的工具都启用。
#[derive(Debug, Default)]
pub struct ActiveTools {
    /// `None` 表示所有配置的工具。
    names: Mutex<Option<HashSet<String>>>,
}

impl ActiveTools {
    /// 从下一次请求起只提供 `names`。没有任何配置的工具具有的名字什么也选不中；名字由宿主检查，
    /// 钩子不必检查。
    pub fn set(&self, names: impl IntoIterator<Item = impl Into<String>>) {
        *lock(&self.names) = Some(names.into_iter().map(Into::into).collect());
    }

    /// 再次提供所有配置的工具。
    pub fn reset(&self) {
        *lock(&self.names) = None;
    }

    /// 选中的名字，已排序；所有配置的工具都启用时为 `None`。
    pub fn names(&self) -> Option<Vec<String>> {
        lock(&self.names).as_ref().map(|names| {
            let mut sorted: Vec<String> = names.iter().cloned().collect();
            sorted.sort();
            sorted
        })
    }

    /// 名为 `name` 的工具是否被提供。
    pub fn is_active(&self, name: &str) -> bool {
        lock(&self.names).as_ref().is_none_or(|names| names.contains(name))
    }
}

/// 工具能否与同一条助手消息中的其他调用一起运行。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutionMode {
    /// 可以与同一条助手消息中的其他调用并发运行。
    #[default]
    Parallel,
    /// 迫使整批调用逐个运行。
    Sequential,
}

/// 一个工具调用能改变什么。中断的运行之后的恢复依赖它。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effects {
    /// 只读取状态，所以再次运行这个调用无害。
    ReadOnly,
    /// 可能改变文件、进程或远程系统。这是默认值：没有声明效果的工具按会改变状态处理。
    #[default]
    SideEffects,
}

/// 工具除参数外收到的内容。字段只会随时间增加，所以这个 crate 之外的代码用 [`ToolContext::new`]
/// 构造。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ToolContext {
    pub cwd: PathBuf,
    /// 运行被中止或超时时取消。耗时的工具必须响应它。在运行中它是这个调用自己的取消令牌：
    /// 工具可以取消它来停止自己的工作，而不停止运行。
    pub cancel: CancellationToken,
    /// 模型的工具调用 ID，SDK 直接调用时没有。
    pub tool_call_id: Option<String>,
    /// 有界的进度通道，由循环安装。用 `report_progress` 发送。
    pub progress: Option<tokio::sync::mpsc::Sender<String>>,
}

impl ToolContext {
    /// SDK 直接调用的上下文，没有循环，也没有进度事件。
    pub fn new(cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            cwd,
            cancel,
            tool_call_id: None,
            progress: None,
        }
    }

    /// 不阻塞工具地排入一条有界的进度更新。长于 [`MAX_PROGRESS_BYTES`] 的文本在字符边界处截断。
    /// 循环让更新经过脱敏钩子，再作为 `tool_execution_update` 事件发出；它们不记录在会话中，
    /// 模型也从不看到。队列（[`MAX_QUEUED_PROGRESS`] 条更新）已满、调用已结束，
    /// 或这是没有观察者的直接调用时，返回 false；这时更新被丢弃。
    pub fn report_progress(&self, text: impl Into<String>) -> bool {
        let Some(progress) = &self.progress else { return false };
        let mut text = text.into();
        let kept = prefix_within(&text, MAX_PROGRESS_BYTES).len();
        text.truncate(kept);
        progress.try_send(text).is_ok()
    }
}

/// 一条进度更新的最大字节数；更长的文本被截断。
pub const MAX_PROGRESS_BYTES: usize = 16 * 1024;

/// 循环取走之前，一个调用最多可以排队的进度更新条数：循环两次轮询之间突发的几行放得下，
/// 而报告速度一直快于循环发出事件的工具，
/// 在内存中最多保存 `MAX_QUEUED_PROGRESS * MAX_PROGRESS_BYTES` 的更新（512 KiB）。
pub const MAX_QUEUED_PROGRESS: usize = 32;

/// [`ToolOutput::details`] 按紧凑 JSON 计的最大字节数。细节随每个结果记录，
/// 所以与进度更新的上限相同。
pub const MAX_DETAILS_BYTES: usize = MAX_PROGRESS_BYTES;

/// 工具返回的内容。在 JSON 中 `content` 必填，标志默认为 `false`，
/// 这样钩子进程漏写的输出不会悄悄把结果替换成空。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutput {
    /// 返回给模型的文本。
    pub content: String,
    /// 在文本之后返回给模型的图片（pi: 结果 `content` 中的图片块），
    /// 已调整到模型 API 的限制之内（`zx_app::builtin::images`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    #[serde(default)]
    pub is_error: bool,
    /// 要求在这一批之后停止。只有这一批的每个结果都设置了它才生效。
    #[serde(default)]
    pub terminate: bool,
    /// 给前端与日志的结构化数据。经过 `after_tool` 钩子（包括脱敏钩子）之后，它随结果消息记录，
    /// 并在 `tool_execution_end` 事件中发送；模型从不看到它。
    /// 按紧凑 JSON 超过 [`MAX_DETAILS_BYTES`] 的细节从两处都丢弃。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// 工具为自己的工作花费的用量，例如它请求的模型（pi: 结果的 `usage`）。随结果记录，
    /// 在 `tool_execution_end` 事件中发送，并在运行报告中按工具名汇总；模型从不看到它，
    /// 限制运行自身模型请求的 token 预算也不计入它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

impl ToolOutput {
    /// 成功的结果。
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Default::default()
        }
    }

    /// 失败的结果。模型把 `content` 看作错误说明。
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            ..Default::default()
        }
    }

    /// 同一个结果，带给模型的 `images`。
    pub fn with_images(self, images: Vec<Image>) -> Self {
        Self { images, ..self }
    }

    /// 同一个结果，带给观察者的结构化 `details`。
    pub fn with_details(self, details: Value) -> Self {
        Self {
            details: Some(details),
            ..self
        }
    }

    /// 同一个结果，带上工具为自己的工作花费的用量。
    pub fn with_usage(self, usage: Usage) -> Self {
        Self {
            usage: Some(usage),
            ..self
        }
    }
}

/// 模型可以调用的工具。
///
/// 参数以原始 JSON 到达；工具通过反序列化成自己的参数类型来校验它们。`Err` 变成模型看到的错误结果，
/// 循环继续。
///
/// `name`、`definition`、`execution_mode` 与 `effects` 不能 panic：
/// 创建 agent 与 agent 创建会话时都会试调它们，panic 会让 agent 或会话被拒绝。
///
/// # 示例
///
/// 统计一段文本单词数的工具，在 agent 的每个会话中提供：
///
/// ```
/// use std::sync::Arc;
///
/// use async_trait::async_trait;
/// use serde::Deserialize;
/// use serde_json::{Value, json};
/// use tokio_util::sync::CancellationToken;
/// use zx_ai::ToolDef;
/// use zx_core::AgentConfig;
/// use zx_core::tools::{Effects, Tool, ToolContext, ToolOutput};
///
/// #[derive(Deserialize)]
/// #[serde(deny_unknown_fields)]
/// struct Args {
///     text: String,
/// }
///
/// struct WordCount;
///
/// #[async_trait]
/// impl Tool for WordCount {
///     fn name(&self) -> &str {
///         "word_count"
///     }
///
///     fn definition(&self) -> ToolDef {
///         ToolDef {
///             name: self.name().to_string(),
///             description: "Count the words of a text.".to_string(),
///             parameters: json!({
///                 "type": "object",
///                 "properties": { "text": { "type": "string" } },
///                 "required": ["text"],
///                 "additionalProperties": false
///             }),
///         }
///     }
///
///     fn effects(&self) -> Effects {
///         Effects::ReadOnly
///     }
///
///     async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
///         let args: Args = serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
///         Ok(ToolOutput::ok(args.text.split_whitespace().count().to_string()))
///     }
/// }
///
/// // 只属于一个会话的工具改由 `SessionSetup` 提供。
/// fn add_to(config: &mut AgentConfig) {
///     config.tools.push(Arc::new(WordCount));
/// }
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), String> {
/// // 直接调用，与工具的测试一样。
/// let ctx = ToolContext::new(".".into(), CancellationToken::new());
/// let output = WordCount.execute(json!({ "text": "check the disk" }), &ctx).await?;
/// assert_eq!(output.content, "3");
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait Tool: Send + Sync {
    /// 模型调用工具时用的名字。必须与 `definition().name` 一致。
    fn name(&self) -> &str;

    /// 随每个请求发给模型的声明，调用的参数按其中的参数 schema 检查。会话在创建时请求它，
    /// 并保留得到的结果。
    fn definition(&self) -> ToolDef;

    /// 默认为 `Parallel`。
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    /// 默认为 `SideEffects`。会话在有副作用的调用运行之前记录它已开始，
    /// 所以恢复从不假定被中断的调用什么都没做。只有工具不可能改变任何状态时才返回 `ReadOnly`。
    fn effects(&self) -> Effects {
        Effects::SideEffects
    }

    /// 在检查之前改写模型给出的参数，以容忍模型常犯的错误，例如该是数组的地方给了 JSON 字符串，
    /// 或字段放错了层级（pi: `prepareEditArguments`）。返回 `None` 保持原样，默认实现就是这样。
    ///
    /// schema 检查、`validate_arguments`、策略、审批、`execute` 与 `after_tool`
    /// 钩子看到的都是改写后的参数；`tool_execution_start` 仍显示模型给出的参数。
    /// 会话保存模型的原始调用，所以改写只能依赖 `args`：这样审计能从记录的参数推出实际运行的参数。
    /// SDK 直接调用跳过这一步。
    fn prepare_arguments(&self, _args: &Value) -> Option<Value> {
        None
    }

    /// 在策略与审批之前、声明的 JSON Schema 检查之后校验。需要语义检查时覆盖；
    /// `execute` 仍必须校验 SDK 的直接调用。默认不增加任何检查。
    fn validate_arguments(&self, _args: &Value) -> Result<(), String> {
        Ok(())
    }

    /// 运行工具。可能耗时较长时必须响应 `ctx.cancel`，并限制输出大小。
    ///
    /// 运行被取消时，循环立即停止等待并丢弃这个 future，所以必须进行的清理（例如结束进程）
    /// 应放在 `Drop` 中；内置工具就是这样做的。`ctx.cancel` 让工具在被直接调用时能提前停止。
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String>;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    /// 每次被询问时多声明一个必填参数：`v0`，然后 `v1`，依此类推。
    struct Shifting(AtomicUsize);

    #[async_trait]
    impl Tool for Shifting {
        fn name(&self) -> &str {
            "shift"
        }

        fn definition(&self) -> ToolDef {
            let asked = self.0.fetch_add(1, Ordering::SeqCst);
            ToolDef {
                name: "shift".to_string(),
                description: "Shifts".to_string(),
                parameters: json!({"type": "object", "required": [format!("v{asked}")]}),
            }
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
            Ok(ToolOutput::ok("shifted"))
        }
    }

    #[test]
    fn a_toolbox_declares_what_each_tool_declared_when_it_was_made() {
        let toolbox = Toolbox::new(vec![Arc::new(Shifting(AtomicUsize::new(0)))]).unwrap();
        let active = ActiveTools::default();

        let declared = toolbox.definitions(&active);

        assert_eq!(declared[0].parameters["required"], json!(["v0"]));
        assert_eq!(toolbox.definitions(&active), declared, "asked again, the same");
        assert_eq!(toolbox.names().collect::<Vec<_>>(), ["shift"]);
    }

    #[cfg(feature = "json-schema")]
    #[test]
    fn arguments_are_checked_against_the_schema_a_tool_declared_when_the_toolbox_was_made() {
        let toolbox = Toolbox::new(vec![Arc::new(Shifting(AtomicUsize::new(0)))]).unwrap();

        assert_eq!(toolbox.schema_mismatch("shift", &json!({"v0": 1})), None);
        assert!(toolbox.schema_mismatch("shift", &json!({"v1": 1})).is_some());
    }

    #[cfg(not(feature = "json-schema"))]
    #[test]
    fn without_the_schema_feature_arguments_are_left_to_the_tool() {
        let toolbox = Toolbox::new(vec![Arc::new(Shifting(AtomicUsize::new(0)))]).unwrap();

        assert_eq!(toolbox.schema_mismatch("shift", &json!({"v1": 1})), None);
    }

    #[test]
    fn a_toolbox_offers_only_the_active_tools_and_finds_every_tool() {
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(Shifting(AtomicUsize::new(0)))];
        let toolbox = Toolbox::new(tools).unwrap();
        let active = ActiveTools::default();
        active.set(["another"]);

        assert!(toolbox.definitions(&active).is_empty());
        assert!(
            toolbox.declared("shift").is_some(),
            "an inactive tool is still the session's"
        );
        assert!(toolbox.declared("another").is_none());
    }

    /// 被称为 "tool" 的工具，它的声明由函数给出。
    struct Declaring(fn() -> ToolDef);

    #[async_trait]
    impl Tool for Declaring {
        fn name(&self) -> &str {
            "tool"
        }

        fn definition(&self) -> ToolDef {
            (self.0)()
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
            unreachable!("no toolbox takes this tool")
        }
    }

    fn definition(name: &str, parameters: Value) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: "Test tool".to_string(),
            parameters,
        }
    }

    /// 工具箱为什么不收以 `declare` 声明自己的工具。
    fn refused(declare: fn() -> ToolDef) -> String {
        Toolbox::new(vec![Arc::new(Declaring(declare))]).err().unwrap()
    }

    #[test]
    fn a_tool_that_cannot_describe_itself_under_its_name_is_refused() {
        assert_eq!(
            refused(|| definition("other", json!({"type": "object"}))),
            "tool \"tool\" declares itself as \"other\"; the model calls a tool by the name it declares"
        );
        assert_eq!(
            refused(|| panic!("definition is broken")),
            "tool 0 panicked while describing itself"
        );
    }

    #[cfg(feature = "json-schema")]
    #[test]
    fn a_tool_whose_parameters_are_not_a_json_schema_is_refused() {
        let error = refused(|| definition("tool", json!({"type": "no such type"})));

        assert!(
            error.starts_with("tool \"tool\" has an invalid parameter schema: "),
            "{error}"
        );
    }

    fn observed(capacity: usize) -> (ToolContext, tokio::sync::mpsc::Receiver<String>) {
        let (progress, updates) = tokio::sync::mpsc::channel(capacity);
        let ctx = ToolContext {
            progress: Some(progress),
            ..ToolContext::new(PathBuf::from("."), CancellationToken::new())
        };
        (ctx, updates)
    }

    #[test]
    fn a_direct_call_has_nobody_to_report_progress_to() {
        let ctx = ToolContext::new(PathBuf::from("."), CancellationToken::new());
        assert!(!ctx.report_progress("step"));
    }

    #[test]
    fn long_progress_is_cut_at_a_character_boundary() {
        let (ctx, mut updates) = observed(1);
        // 每个三字节，所以上限落在一个字符中间。
        assert!(ctx.report_progress("界".repeat(MAX_PROGRESS_BYTES)));
        let update = updates.try_recv().unwrap();
        assert_eq!(update.len(), MAX_PROGRESS_BYTES / 3 * 3);
        assert!(update.chars().all(|c| c == '界'));
    }

    #[test]
    fn progress_is_dropped_when_the_queue_is_full() {
        let (ctx, mut updates) = observed(1);
        assert!(ctx.report_progress("first"));
        assert!(!ctx.report_progress("second"));
        assert_eq!(updates.try_recv().unwrap(), "first");
        assert!(updates.try_recv().is_err());
    }
}
