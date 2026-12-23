//! 子命令所依托的应用，每个进程读取与连接一次，连同它的追踪导出；以及它的 agent 的会话。它们要说的话写到
//! stderr。

use anyhow::Result;
use zx_app::config::Config;
use zx_app::otel::{self, Telemetry, TraceHook};
use zx_app::{Application, ConfiguredAgent, NoModel, Overrides};
use zx_core::Session;
use zx_core::transcript::Transcript;
use zx_util::stdio::eprint_line;

/// 环境没有指明服务名时，追踪数据的 `service.name`：程序的名字。
const SERVICE_NAME: &str = "zx-agent";

/// 运行子命令 `body`，它得到按环境的配置与 `overrides` 连接好的应用，启动时的提示已写到 stderr。
/// 读不了的 config.toml、导出器拒绝的端点与缺少模型都是配置错误，在 `body` 开始前报告。
///
/// 环境指定了 OTLP 端点时导出追踪数据（[`otel::with_telemetry`]），由 `traces` 给出的钩子观察各次运行，
/// 并在 stderr 上说明；没能全部导出时在 `body` 返回后说明原因。导出从不改变退出码。
///
/// zx-im 也以同样的方式连接：zx-app 既不打印，也不提及各程序的选项，两个程序不共用代码。
pub(crate) async fn with_application<B>(
    overrides: Overrides,
    traces: fn(&Telemetry) -> TraceHook,
    body: B,
) -> Result<u8>
where
    B: AsyncFnOnce(Application) -> Result<u8>,
{
    let config = Config::from_environment()?;
    let proxy = config.proxy.clone();
    let (code, exported) = otel::with_telemetry(SERVICE_NAME, &proxy, async move |telemetry: Option<&Telemetry>| {
        if telemetry.is_some() {
            eprint_line(otel::EXPORT_NOTICE);
        }
        let app = Application::connect(config, overrides).await.map_err(with_model_hint)?;
        for notice in app.notices() {
            eprint_line(notice);
        }
        body(app.set_traces(telemetry.map(traces))).await
    })
    .await?;
    if let Err(error) = exported {
        eprint_line(&format!("[otel] {error:#}"));
    }
    code
}

/// `error`；没有给出模型时，改为列出给出模型的方式：`--model` 优先于应用读取的 `ZX_MODEL`，
/// 后者又优先于 config.toml。
fn with_model_hint(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<NoModel>() {
        Some(no_model) => anyhow::anyhow!(
            "no model: pass --model, set ZX_MODEL, or set model in {}",
            no_model.config_file
        ),
        None => error,
    }
}

/// 打开 `agent` 已保存的会话 `id`。被截断的最后一条记录（下一条记录会替换它）在 stderr 上报告。
pub(crate) async fn open_session(agent: &ConfiguredAgent, id: &str) -> Result<Session> {
    let session = agent.open(id).await?;
    let cut_off = session.with_transcript(Transcript::incomplete_tail_bytes)?;
    if cut_off > 0 {
        eprint_line(&format!(
            "[session] recovered incomplete final record; its {cut_off} bytes are cut off before the next record"
        ));
    }
    Ok(session)
}

/// 像 [`open_session`] 那样打开 `agent` 的会话 `id`；没有 ID 时新建 `agent` 的会话。
pub(crate) async fn open_or_create(agent: &ConfiguredAgent, id: Option<&str>) -> Result<Session> {
    match id {
        Some(id) => open_session(agent, id).await,
        None => agent.create(None).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_model_names_the_programs_ways_to_give_one() {
        let no_model = NoModel {
            config_file: "/home/me/.zx-agent/config.toml".into(),
        };
        assert_eq!(
            format!("{:#}", with_model_hint(no_model.into())),
            "no model: pass --model, set ZX_MODEL, or set model in /home/me/.zx-agent/config.toml"
        );
        let other = with_model_hint(anyhow::anyhow!("something else"));
        assert_eq!(format!("{other:#}"), "something else");
    }
}
