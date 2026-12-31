//! 运行的 OpenTelemetry 追踪，在标准环境变量指定了端点时以 OTLP over HTTP（protobuf）导出。
//!
//! 一次运行是一条追踪：一个 `run` span，每次尝试一个 `attempt` span，若干 `step` span，
//! 以及模型请求、工具调用与摘要的 span，时间取自事件的 `atMs`。用 [`TraceParent`] 做出钩子时，
//! 运行接续调用方的追踪。token 用量与花费是所属 span 的属性；指标由收集器从 span 推导。
//! 只发出元数据：ID、名字、计数、token 用量、时长与结果。用户输入、模型输出、
//! 工具参数与结果从不发出，理由与错误文本也不发出，因为它们可能引用前者。
//!
//! 事件怎样变成 span 见 `spans`。

mod spans;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{SpanContext, TraceContextExt, TracerProvider};
use opentelemetry::{Key, Value};
use opentelemetry_otlp::{
    OTEL_EXPORTER_OTLP_TIMEOUT, OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT, OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, SpanExporter,
    WithHttpConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::resource::{EnvResourceDetector, ResourceDetector};
use opentelemetry_sdk::trace::{self, SdkTracerProvider, SpanData};
use zx_ai::Proxy;
use zx_ai::http_client::routed;
use zx_util::sync::lock;

use self::spans::Spans;
pub use self::spans::TraceHook;
use crate::config::env_value;

/// 两个变量中任何一个都会开启追踪导出。按 OTLP 规范，第一个按原样使用，第二个在后面加上
/// `/v1/traces`。
const ENDPOINT_ENVS: [&str; 2] = ["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "OTEL_EXPORTER_OTLP_ENDPOINT"];
/// 可能携带收集器凭据的变量，例如授权请求头。命令不能继承它们，指标用的那个也一样：
/// 本进程不导出指标，但其他程序可能设置了这个变量。
pub(crate) const HEADER_ENVS: [&str; 3] = [
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
];
/// 调用方经环境变量传入的 W3C trace context，与 `otel-cli` 及它所插桩的脚本的做法相同：
/// `traceparent` 请求头的值，以及可选的 `tracestate`。
const TRACE_CONTEXT_ENVS: [&str; 2] = ["TRACEPARENT", "TRACESTATE"];
/// 收尾时等待收集器的时长：SDK 自己的默认值。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// 指定服务名的标准变量。
const SERVICE_NAME_ENV: &str = "OTEL_SERVICE_NAME";
/// 指定服务名的资源属性，可以写在 `OTEL_RESOURCE_ATTRIBUTES` 中。
const SERVICE_NAME_ATTRIBUTE: &str = "service.name";
/// tracer 的名字，即每个 span 的插桩范围：agent 的运行，不论由哪个宿主导出。
const TRACER_NAME: &str = "zx-agent";

/// 从调用方收到的 W3C trace context：`traceparent` 与 `tracestate` 请求头的值，或环境变量
/// `TRACEPARENT` 与 `TRACESTATE` 的值。经 [`Telemetry::hook_under`] 观察的运行接续这条追踪，
/// 位于调用方的 span 之下。
#[derive(Clone, Debug, PartialEq)]
pub struct TraceParent {
    context: SpanContext,
}

impl TraceParent {
    /// `traceparent` 不是合法的请求头值时为 `None`：格式不对、十六进制用了大写，或 trace ID、span
    /// ID 全为零。格式错误的 `tracestate` 被忽略，这是规范允许的。
    pub fn parse(traceparent: &str, tracestate: Option<&str>) -> Option<Self> {
        let mut carrier = HashMap::new();
        carrier.insert("traceparent".to_string(), traceparent.trim().to_string());
        if let Some(state) = tracestate {
            carrier.insert("tracestate".to_string(), state.to_string());
        }
        let extracted = TraceContextPropagator::new().extract(&carrier);
        let span = extracted.span();
        let context = span.span_context();
        context.is_valid().then(|| Self {
            context: context.clone(),
        })
    }

    /// 取自 `TRACEPARENT` 与 `TRACESTATE`：`TRACEPARENT` 未设置或为空白时为 `Ok(None)`；
    /// 已设置但不是合法的请求头值时返回写明该变量的错误。
    pub fn from_env() -> Result<Option<Self>> {
        let [parent, state] = TRACE_CONTEXT_ENVS.map(|name| env_value(name).filter(|value| !value.trim().is_empty()));
        let Some(parent) = parent else {
            return Ok(None);
        };
        Self::parse(&parent, state.as_deref())
            .map(Some)
            .ok_or_else(|| anyhow!("{} is not a W3C traceparent: {parent:?}", TRACE_CONTEXT_ENVS[0]))
    }

    /// 追踪的 ID，32 位十六进制数字。
    pub fn trace_id(&self) -> String {
        self.context.trace_id().to_string()
    }

    /// 调用方的 span，16 位十六进制数字。
    pub fn span_id(&self) -> String {
        self.context.span_id().to_string()
    }
}

/// 把运行的事件导出为 OpenTelemetry 追踪。把 [`hook`](Self::hook) 注册到 agent 的钩子中（它观察该
/// agent 的每个会话），并在进程退出前调用 [`shutdown`](Self::shutdown)。
pub struct Telemetry {
    tracer_provider: SdkTracerProvider,
    spans: Arc<Mutex<Spans>>,
    /// 收集器收下了什么（[`Counting`]）；导出器由宿主自己配置时无从得知。
    received: Option<Arc<Mutex<Received>>>,
}

impl Telemetry {
    /// 以服务名 `service_name` 导出到标准变量指定的端点：`service_name` 是宿主的名字，
    /// 用来区分不同程序的追踪，除非环境变量指定了服务名：规范优先采用的 `OTEL_SERVICE_NAME`，其次是
    /// `OTEL_RESOURCE_ATTRIBUTES` 中的 `service.name`。
    ///
    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` 或 `OTEL_EXPORTER_OTLP_ENDPOINT`
    /// 已设置且非空时发出追踪；两者都没有时为 `None`，此时什么都不发送。其他标准变量由 SDK 读取，
    /// 例如 `OTEL_EXPORTER_OTLP_HEADERS`。请求经 config.toml 的
    /// `proxy`（[`Config::proxy`](crate::config::Config::proxy)）发送。
    /// 错误表示导出器拒绝的配置，例如无效的端点，或者代理不是 `http://` 形式的 URL。
    pub fn from_env(service_name: &str, proxy: &Proxy) -> Result<Option<Self>> {
        if ENDPOINT_ENVS.iter().all(|name| env_value(name).is_none()) {
            return Ok(None);
        }
        Ok(Some(Self::exporting(exporter(proxy)?, resource(service_name))))
    }

    /// 经 `exporter` 成批导出，数着收集器收下了多少。
    fn exporting(exporter: impl trace::SpanExporter + 'static, resource: Resource) -> Self {
        let received = Arc::default();
        let tracer_provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_batch_exporter(Counting {
                exporter,
                received: Arc::clone(&received),
            })
            .build();
        Self {
            received: Some(received),
            ..Self::with_provider(tracer_provider)
        }
    }

    /// 经 `tracer_provider` 导出追踪，例如带有宿主自己配置的导出器的 tracer provider。
    /// 导出器要放在批处理器后面：简单处理器在 span 结束的地方发送，运行要等它。
    pub fn with_provider(tracer_provider: SdkTracerProvider) -> Self {
        let spans = Spans::new(tracer_provider.tracer(TRACER_NAME));
        Self {
            tracer_provider,
            spans: Arc::new(Mutex::new(spans)),
            received: None,
        }
    }

    /// 要注册到 agent 的钩子：它观察 agent 各会话的运行，每次运行开始自己的一条追踪。
    pub fn hook(&self) -> TraceHook {
        self.trace_hook(None)
    }

    /// 运行接续调用方追踪的钩子：每个 `run` span 以及每次手动摘要都是 `parent` 所指 span 的子
    /// span。
    pub fn hook_under(&self, parent: &TraceParent) -> TraceHook {
        self.trace_hook(Some(parent.context.clone()))
    }

    fn trace_hook(&self, caller: Option<SpanContext>) -> TraceHook {
        TraceHook {
            spans: Arc::clone(&self.spans),
            caller,
        }
    }

    /// 结束仍然打开的 span，导出缓冲中的内容，最多等待收集器 `SHUTDOWN_TIMEOUT`。没有等到时失败；
    /// 由 [`from_env`](Self::from_env) 导出时，有 span 没有送达也算失败，错误写明有多少个以及原因。
    ///
    /// 之后发出的事件不再导出。
    pub async fn shutdown(self) -> Result<()> {
        let begun = {
            let mut spans = lock(&self.spans);
            spans.end_all(SystemTime::now());
            spans.begun
        };
        // 收尾会阻塞，直到最后一批发送完毕或时间用完。
        let flushed = tokio::task::spawn_blocking(move || {
            self.tracer_provider
                .shutdown_with_timeout(SHUTDOWN_TIMEOUT)
                .context("cannot export the remaining spans")
        })
        .await
        .context("the export failed")?;
        let Some(received) = self.received else {
            return flushed;
        };
        let Received { spans, failure } = std::mem::take(&mut *lock(&received));
        // 收尾之后，仍在运行的会话还可能开始并送出 span，所以收下的可能比 `begun` 多。
        let lost = begun.saturating_sub(spans);
        if lost == 0 {
            return flushed;
        }
        // 每一批都送出了的话，少的只能是队列满时丢弃的。
        let cause = flushed.err().or_else(|| failure.map(anyhow::Error::msg));
        let cause = cause.unwrap_or_else(|| anyhow!("the export queue was full"));
        Err(cause.context(format!("{lost} of {begun} spans were not exported")))
    }
}

/// 收集器收下了什么：由批处理器的线程记下，收尾时读。
#[derive(Debug, Default)]
struct Received {
    spans: u64,
    /// 最近一次没能送出一批的原因。
    failure: Option<String>,
}

/// `exporter`，记下收集器收下了什么。没有它就无从得知丢了什么：批处理器的队列满时丢弃 span，
/// 送出一批失败时丢弃这一批，两者 SDK 都只写进自己的日志，这里没有打开它。
#[derive(Debug)]
struct Counting<E> {
    exporter: E,
    received: Arc<Mutex<Received>>,
}

impl<E: trace::SpanExporter> trace::SpanExporter for Counting<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let count = batch.len() as u64;
        let sent = self.exporter.export(batch).await;
        let mut received = lock(&self.received);
        match &sent {
            Ok(()) => received.spans += count,
            Err(error) => received.failure = Some(error.to_string()),
        }
        sent
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }
}

/// 在启动了追踪导出的情况下运行 `body`，返回它的结果：环境变量指定了 OTLP 端点时，以服务名
/// `service_name`（宿主的名字）导出，经 config.toml 的 `proxy` 发送（[`Telemetry::from_env`]）；
/// `body` 返回后，不论返回什么，本函数都在返回前把剩下要导出的内容发送出去。`body` 得到这个导出，
/// 没有导出时为 `None`，用它的钩子观察各 agent 的运行
/// （[`Application::set_traces`](crate::Application::set_traces)）。
///
/// 导出器拒绝其配置（例如端点无效）时，在 `body` 开始之前失败。导出从不改变 `body` 的结果。
/// 要让用户知道的事经 `tell` 交给宿主：开始导出时，以及有 span 没有送达时，后者连同原因
/// （[`Telemetry::shutdown`]）。
pub async fn with_telemetry<T>(
    service_name: &str,
    proxy: &Proxy,
    tell: impl Fn(&str),
    body: impl AsyncFnOnce(Option<&Telemetry>) -> Result<T>,
) -> Result<T> {
    let telemetry = Telemetry::from_env(service_name, proxy)?;
    if telemetry.is_some() {
        tell("[otel] exporting traces over OTLP/HTTP");
    }
    let result = body(telemetry.as_ref()).await;
    if let Some(telemetry) = telemetry
        && let Err(error) = telemetry.shutdown().await
    {
        tell(&format!("[otel] {error:#}"));
    }
    result
}

/// 发往标准变量所指端点的 span 导出器，经 `proxy` 发送。
/// 导出器自己创建的客户端经环境变量中的代理发送；其他代理则要用在这里创建的同类客户端。
fn exporter(proxy: &Proxy) -> Result<SpanExporter> {
    const SET_UP: &str = "cannot set up the OTLP span exporter";
    let builder = SpanExporter::builder().with_http();
    let route = match proxy {
        Proxy::FromEnvironment => return builder.build().context(SET_UP),
        Proxy::Direct => None,
        Proxy::Through(proxies) => Some(routed(proxies).map_err(|error| anyhow!("[proxy]: {error}"))?),
    };
    builder
        .with_http_client(blocking_client(route)?)
        .build()
        .context(SET_UP)
}

/// 导出器本会自己创建的阻塞式客户端，超时相同，经 `route` 发送，没有时直连。
/// 与导出器创建客户端的方式一样，在单独的线程上创建：阻塞式客户端不能在运行 async
/// 任务的线程上创建。
fn blocking_client(route: Option<reqwest::Proxy>) -> Result<reqwest::blocking::Client> {
    let timeout = export_timeout();
    std::thread::spawn(move || {
        let builder = reqwest::blocking::Client::builder().timeout(timeout).no_proxy();
        match route {
            Some(route) => builder.proxy(route),
            None => builder,
        }
        .build()
    })
    .join()
    // panic 钩子已经说明了原因。
    .map_err(|_| anyhow!("the thread making the trace export's HTTP client panicked"))?
    .context("cannot build the trace export's HTTP client")
}

/// 一次导出请求最多可以用多久：取标准变量，单位毫秒，与导出器为自己的客户端读取的方式相同；
/// 否则用其默认值。
fn export_timeout() -> Duration {
    [OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, OTEL_EXPORTER_OTLP_TIMEOUT]
        .iter()
        // 不是数字的值被跳过，与导出器的做法相同。
        .find_map(|name| env_value(name)?.parse().ok())
        .map_or(OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT, Duration::from_millis)
}

/// 追踪所来自的资源：SDK 的资源，带有它自己的属性与 `OTEL_RESOURCE_ATTRIBUTES` 中的属性，服务名按
/// [`Telemetry::from_env`] 描述的规则确定，环境没有给出时为 `default_name`。若不加干预，SDK
/// 会让该变量中的 `service.name` 优先于 `OTEL_SERVICE_NAME`，并把未命名的服务命名为
/// `unknown_service:<executable>`。
fn resource(default_name: &str) -> Resource {
    let named = env_value(SERVICE_NAME_ENV).map(Value::from).or_else(|| {
        EnvResourceDetector::new()
            .detect()
            .get(&Key::from_static_str(SERVICE_NAME_ATTRIBUTE))
    });
    Resource::builder()
        .with_service_name(named.unwrap_or_else(|| Value::from(default_name.to_string())))
        .build()
}

#[cfg(test)]
mod tests {
    use zx_core::events::{EVENT_SCHEMA_VERSION, Event, EventKind};

    use super::*;

    const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    /// 记下收到多少个 span 的收集器；测试握着锁时，它一个也不收。
    #[derive(Clone, Debug, Default)]
    struct Collector(Arc<Mutex<u64>>);

    impl trace::SpanExporter for Collector {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            *lock(&self.0) += batch.len() as u64;
            Ok(())
        }
    }

    /// 让 `telemetry` 观察 `runs` 次运行，每次一个 span。
    fn observe(telemetry: &Telemetry, runs: u64) {
        for run in 0..runs {
            let event = Event {
                schema_version: EVENT_SCHEMA_VERSION,
                seq: run,
                at_ms: run,
                session_id: "s1".into(),
                run_id: format!("r{run}"),
                event: EventKind::RunStart {
                    model: "m".into(),
                    provider: "p".into(),
                },
            };
            lock(&telemetry.spans).apply(&event, None);
        }
    }

    #[tokio::test]
    async fn spans_that_a_full_queue_dropped_are_counted_at_the_end() {
        // 比队列（2048）与正在发送的一批（512）加起来还多。
        const RUNS: u64 = 4000;
        let collector = Collector::default();
        let telemetry = Telemetry::exporting(collector.clone(), Resource::builder().build());
        {
            let _busy = lock(&collector.0);
            observe(&telemetry, RUNS);
        }

        let error = format!("{:#}", telemetry.shutdown().await.unwrap_err());

        let lost = RUNS - *lock(&collector.0);
        assert!(lost > 0);
        assert_eq!(
            error,
            format!("{lost} of {RUNS} spans were not exported: the export queue was full")
        );
    }

    #[tokio::test]
    async fn an_export_that_lost_nothing_ends_well() {
        let collector = Collector::default();
        let telemetry = Telemetry::exporting(collector.clone(), Resource::builder().build());
        observe(&telemetry, 3);
        telemetry.shutdown().await.unwrap();
        assert_eq!(*lock(&collector.0), 3);
    }

    #[test]
    fn traceparents_are_checked_before_use() {
        let parent = TraceParent::parse(TRACEPARENT, None).unwrap();
        assert_eq!(parent.trace_id(), "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parent.span_id(), "00f067aa0ba902b7");
        assert_eq!(TraceParent::parse(&format!("  {TRACEPARENT}\n"), None), Some(parent));
        for invalid in [
            "",
            "garbage",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ] {
            assert_eq!(TraceParent::parse(invalid, None), None, "{invalid:?}");
        }
    }
}
